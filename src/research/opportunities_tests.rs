use super::*;
use crate::openai_inventory::{accounting::{AccountingCache, record_funding}, *};
use crate::research::{Archive, Bar};
use rust_decimal::Decimal;

const MIDNIGHT: u64 = 20_000 * DAY - 8 * 3_600_000;

fn empty() -> Snapshot {
    Snapshot::new(InventoryConfig::default()).unwrap()
}

fn paired(direction: Direction, completed: u64) -> Snapshot {
    let mut s = empty();
    s.direction = direction;
    for (action, name, t, spread) in [
        (Action::Open, "old", MIDNIGHT - DAY, 40),
        (Action::Close, "close", completed - 1, 32),
    ] {
        for venue in [Venue::Lighter, Venue::Entropy] {
            let price = 1300 + if venue.index() == direction.short() { spread } else { 0 };
            s.record_fill(&Fill {
                id: name.into(), order_id: format!("{name}-v2-1"), venue,
                side: direction.side(venue, action), units: 1000, price: Decimal::from(price),
                fee: Decimal::new(1, 2), time_ms: t + venue.index() as u64,
            }, None).unwrap();
        }
    }
    s.closed_lot_allocations.insert("close".into(),
        vec![CloseAllocation { lot_id: "old".into(), units: 1000 }]);
    s.closed_groups = 1;
    s
}

fn bar(s: &mut Series, at: u64, open: i64, reverse: bool) {
    let mut sides = [open * SCALE, -(open + 1) * SCALE];
    if reverse { sides.reverse(); }
    s.record(Bar::new(at, sides));
}

fn chart(spreads: &[i64], reverse: bool) -> Series {
    let mut series = Series::default();
    for (i, &v) in spreads.iter().enumerate() {
        bar(&mut series, MIDNIGHT + i as u64 * FIVE, v, reverse);
    }
    series
}

fn rows(series: &Series, now: u64, s: &Snapshot) -> Value {
    let a = AccountingCache::default().report(s, &Default::default(), now);
    assert!(serde_json::to_value(&a).unwrap().get("profitable_closes").is_none());
    History::build(series, now).report(&a, now)["days"].clone()
}

#[test]
fn only_completed_separate_candles_and_executable_sides_can_make_a_wave() {
    let mut candles = chart(&[40], false);
    bar(&mut candles, MIDNIGHT + 1000, 20, false);
    // This high/low pair has no observable order from the candle alone.
    assert_eq!(rows(&candles, MIDNIGHT + FIVE, &empty())[0]["total"], 0);
    // An opening spread of 32 is only a 7U contraction including the bid/ask.
    bar(&mut candles, MIDNIGHT + FIVE, 32, false);
    bar(&mut candles, MIDNIGHT + 2 * FIVE, 31, false);
    assert_eq!(rows(&candles, MIDNIGHT + 3 * FIVE - 1, &empty())[0]["total"], 0);
    assert_eq!(rows(&candles, MIDNIGHT + 3 * FIVE, &empty())[0],
        json!({"day":20000, "total":1, "captured":0, "missed":0, "pending":1}));
}

#[test]
fn a_sustained_drop_is_one_wave_and_one_pair_cannot_credit_two_waves() {
    for (reverse, dir, wrong) in [
        (false, Direction::LighterShort, Direction::LighterLong),
        (true, Direction::LighterLong, Direction::LighterShort),
    ] {
        let candles = chart(&[40, 31, 28, 20, 20, 21, 40, 31, 32], reverse);
        let now = MIDNIGHT + 9 * FIVE;
        let t = MIDNIGHT + 5 * FIVE;
        assert_eq!(rows(&candles, now, &paired(dir, t))[0],
            json!({"day":20000, "total":2, "captured":1, "missed":1, "pending":0}));
        assert_eq!(rows(&candles, now, &paired(wrong, t))[0]["missed"], 2);
        assert_eq!(rows(&candles, now, &paired(dir, MIDNIGHT + FIVE - 1))[0]["missed"], 2);
        assert_eq!(rows(&candles, now, &paired(dir, MIDNIGHT + FIVE))[0]["captured"], 1);
    }
}

#[test]
fn funding_fees_takeovers_and_unverified_ledger_do_not_fabricate_captures() {
    let candles = chart(&[40, 31, 32], false);
    let now = MIDNIGHT + 3 * FIVE;
    let mut s = paired(Direction::LighterShort, now - 1);
    assert_eq!(rows(&candles, now, &s)[0]["captured"], 1);
    let mut emergency = s.clone();
    for venue in [Venue::Lighter, Venue::Entropy] {
        emergency.emergency_fill_allocations.insert(format!("{venue:?}:close"),
            s.closed_lot_allocations["close"].clone());
    }
    assert_eq!(rows(&candles, now, &emergency)[0]["missed"], 1);
    // 0.1 * 8 less four 0.01 fees and 0.76 funding is exactly zero.
    record_funding(&mut s, Funding { venue: Venue::Entropy, id: "paid".into(),
        amount: Decimal::new(-76, 2), time_ms: MIDNIGHT }).unwrap();
    assert_eq!(rows(&candles, now, &s)[0]["missed"], 1);
    s.funding_ids.insert("missing".into());
    assert_eq!(rows(&candles, now, &s)[0],
        json!({"day":20000, "total":1, "captured":0, "missed":0, "pending":1}));
}

#[test]
fn gaps_do_not_bridge_and_midnight_uses_the_first_qualifying_day() {
    let mut c = Series::default();
    for (i, value) in [(0, 40), (2, 31), (3, 40), (4, 31), (6, 42)] {
        bar(&mut c, MIDNIGHT + i * FIVE, value, false);
    }
    let now = MIDNIGHT + DAY;
    bar(&mut c, now - FIVE, 40, false);
    bar(&mut c, now, 31, false);
    bar(&mut c, now + FIVE, 32, false);
    assert_eq!(rows(&c, now + 2 * FIVE, &empty()), json!([
        {"day":20000, "total":1, "captured":0, "missed":0, "pending":1},
        {"day":20001, "total":1, "captured":0, "missed":1, "pending":0}
    ]));
}

#[test]
fn restore_seven_days_of_existing_bars_without_enlarging_the_chart() {
    let temp = std::env::temp_dir().join(format!("opportunity-{}.sqlite", uuid::Uuid::new_v4()));
    let now = MIDNIGHT + 7 * DAY + 3 * FIVE;
    {
        let db = Archive::open(&temp, now).unwrap().db;
        for d in 0..8 {
            for (slot, spread) in [(0, 40), (1, 31), (2, 32)] {
                let t = MIDNIGHT + d * DAY + slot * FIVE;
                let b = Bar::new(t, [spread * SCALE, -(spread + 1) * SCALE]);
                db.execute("INSERT INTO bars_5m(start_ms,bar) VALUES(?1,?2)",
                    rusqlite::params![t, serde_json::to_string(&b).unwrap()]).unwrap();
            }
        }
    }
    let series = Archive::open(&temp, now).unwrap().series;
    std::fs::remove_file(&temp).unwrap();
    assert_eq!(series.json(now)["5m"].as_array().unwrap().len(), 3);
    assert_eq!(series.ranges.len(), 21);
    let days = rows(&series, now, &empty());
    assert_eq!(days.as_array().unwrap().len(), 7);
    assert_eq!(days[0]["day"], 20001);
    assert_eq!(days[6]["day"], 20007);
    assert!(days.as_array().unwrap().iter().all(|d| d["missed"] == 1));
}
