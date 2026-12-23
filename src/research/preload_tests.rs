use super::*;

const NOW: u64 = DAY * 20_000 + 25_000;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("preload-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir.join(FILE))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}

fn sample(at: u64, premium: i64) -> Sample {
    let levels = |best: i64, step: i64| (0..6).map(|i| Level {
        price: Decimal::new(best + i * step, 8),
        units: 200 + i,
    }).collect();
    let book = |bid: i64| Book {
        received_ms: at - 100,
        connected: true,
        bids: levels(bid, -10_000),
        asks: levels(bid + 2_500_000, 10_000),
    };
    Sample {
        at,
        books: [book(1500 * SCALE + premium), book(1500 * SCALE)],
        marks: Default::default(),
    }
}

#[test]
fn startup_bounds_timestamps_preserves_gaps_and_swaps_short_to_long_order() {
    let path = Fixture::new();
    let mut a = Archive::open(&path.0, NOW).unwrap();
    let slot = bucket(NOW, FIVE);
    for ago in (1..=99).rev() {
        if ago == 7 { continue; }
        let t = slot - ago * FIVE;
        a.save(&sample(t, 30 * SCALE)).unwrap();
        a.save(&sample(t + 298_000, 42 * SCALE + 1)).unwrap();
        let mut stale = sample(t + 299_000, 100 * SCALE);
        stale.books[0].received_ms -= 10_000;
        a.save(&stale).unwrap();
    }
    let mut current = sample(NOW, -5 * SCALE);
    current.books[1].asks.truncate(2);
    a.save(&current).unwrap();

    let result = read_preload(&path.0, NOW).unwrap();
    assert_eq!(result.bars.len(), 97); // 97 closed minus one gap, plus the current slot.
    let first = slot - 97 * FIVE + 298_000;
    assert_eq!(result.bars[0], (first, [Decimal::new(-4_202_500_001, 8), Decimal::new(4_197_500_001, 8)]));
    assert!(!result.bars.iter().any(|(at,_)| bucket(*at,FIVE) == slot - 7 * FIVE));
    assert_eq!(result.bars.last().unwrap(), &(NOW, [Decimal::new(4975,3), Decimal::new(-5025,3)]));
    assert_eq!(result.seconds.first().unwrap().0, slot - 96 * FIVE);
    assert_eq!(result.seconds.len(), 95 * 2 + 1);
    assert!(result.seconds.windows(2).all(|p| p[0].0 < p[1].0));
    let (at, b) = result.seconds.last().unwrap();
    assert_eq!(*at, NOW);
    assert_eq!(b[0].bids.len(), 5);
    assert_eq!(b[1].asks.len(), 2);
    assert_eq!(b[1].bids[4].units, 204);
    assert_eq!(b[1].bids[4].price, Decimal::new(1500 * SCALE - 40_000, 8));
    assert_eq!(b[1].received_ms, NOW - 100);
    // The live archive can keep writing, and a late read must not peek ahead.
    a.save(&sample(NOW + 1000, 90 * SCALE)).unwrap();
    let old = read_preload(&path.0, NOW).unwrap();
    assert_eq!(old.seconds.last().unwrap().0, NOW);
    assert!(old.bars.iter().all(|(t,_)| *t < slot));
}

#[test]
fn eight_hour_depth_rolls_on_the_five_minute_boundary_and_keeps_the_prior_close_only_for_trend() {
    let path = Fixture::new();
    let mut archive = Archive::open(&path.0, NOW).unwrap();
    let slot = bucket(NOW, FIVE);
    let start = slot - 8 * 3_600_000;
    for at in [start - 1000, start, start + FIVE - 1000, start + FIVE,
        slot - 1000, slot, slot + FIVE - 1000, slot + FIVE] {
        archive.save(&sample(at, 31 * SCALE)).unwrap();
    }
    let before = read_preload(&path.0, slot + FIVE - 1).unwrap();
    assert_eq!(before.bars.first().unwrap().0, start - 1000);
    assert_eq!(before.seconds.first().unwrap().0, start);
    assert_eq!(before.seconds.last().unwrap().0, slot + FIVE - 1000);
    let after = read_preload(&path.0, slot + FIVE).unwrap();
    assert_eq!(after.bars.first().unwrap().0, start + FIVE - 1000);
    assert_eq!(after.seconds.first().unwrap().0, start + FIVE);
    assert_eq!(after.seconds.last().unwrap().0, slot + FIVE);
    assert_eq!(DEPTH_LIMIT, 29_100);
}

#[test]
fn missing_corrupt_or_wrong_archive_is_not_created_repaired_or_written() {
    let path = Fixture::new();
    assert!(read_preload(&path.0, NOW).is_err());
    assert!(!path.0.exists());
    std::fs::write(&path.0, b"invalid archive").unwrap();
    assert!(read_preload(&path.0, NOW).is_err());
    assert_eq!(std::fs::read(&path.0).unwrap(), b"invalid archive");
    let path = Fixture::new();
    {
        let mut a = Archive::open(&path.0, NOW).unwrap();
        a.save(&sample(NOW, 30 * SCALE)).unwrap();
        a.db.pragma_update(None, "user_version", 2).unwrap();
        assert!(read_preload(&path.0, NOW).is_err());
        a.db.pragma_update(None, "user_version", 1).unwrap();
        a.db.pragma_update(None, "application_id", 0).unwrap();
        assert!(read_preload(&path.0, NOW).is_err());
        a.db.pragma_update(None, "application_id", APP_ID).unwrap();
    }
    let before = std::fs::read(&path.0).unwrap();
    let old = read_preload(&path.0, NOW + 91 * DAY).unwrap();
    assert!(old.seconds.is_empty() && old.bars.is_empty());
    assert_eq!(std::fs::read(&path.0).unwrap(), before);
    assert_eq!(read_preload(&path.0, NOW).unwrap().seconds.len(), 1);
}

#[test]
fn malformed_books_and_unverified_candles_are_never_replayed() {
    let path = Fixture::new();
    let mut a = Archive::open(&path.0, NOW).unwrap();
    let slot = bucket(NOW, FIVE);
    let edits = [
        "l_valid=0", "e_connected=0", "l_received_ms=at_ms+1", "e_received_ms=at_ms-1501",
        "e_bids=zeroblob(81)", "l_asks=zeroblob(15)", "e_asks=zeroblob(16)", "e_bids=NULL",
        "l_bids=l_asks", "at_ms=at_ms+1000", "l_valid=-1",
    ];
    for (i, edit) in edits.iter().enumerate() {
        let t = slot - (edits.len() as u64 + 1 - i as u64) * FIVE;
        a.save(&sample(t, 31 * SCALE)).unwrap();
        a.db.execute(&format!("UPDATE seconds SET {edit} WHERE second=?1"),[t/1000]).unwrap();
    }
    a.save(&sample(slot - FIVE, 32 * SCALE)).unwrap();
    a.db.execute("UPDATE bars_5m SET bar=json_set(bar,'$.close[1]',1) WHERE start_ms=?1",
        [slot-FIVE]).unwrap();
    a.save(&sample(NOW, 33 * SCALE)).unwrap();
    let result = read_preload(&path.0, NOW).unwrap();
    assert_eq!(result.seconds.len(), 2);
    assert_eq!(result.bars.len(), 1);
    assert_eq!(result.bars[0].0, NOW);
}

#[test]
fn exclusive_database_fails_closed_and_is_readable_after_unlock() {
    let path = Fixture::new();
    let mut a = Archive::open(&path.0, NOW).unwrap();
    a.save(&sample(NOW, 32 * SCALE)).unwrap();
    a.db.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;").unwrap();
    assert!(read_preload(&path.0, NOW).is_err());
    a.db.execute_batch("ROLLBACK;").unwrap();
    assert_eq!(read_preload(&path.0, NOW).unwrap().seconds.len(), 1);
}

#[test]
fn archived_closes_and_depth_restore_strategy_history_without_trading() {
    use crate::openai_inventory::{MarketPair, Snapshot, moving::Trend, strategy};

    let path = Fixture::new();
    let mut archive = Archive::open(&path.0, NOW).unwrap();
    let start = bucket(NOW, FIVE) - 97 * FIVE;
    for i in 0..97 {
        let at = start + i * FIVE + FIVE - 1000;
        let value = 30 + (i / 12) as i64 * 2;
        archive.save(&sample(at, value * SCALE)).unwrap();
    }
    // The still-open candle must not change the trend of the 97 closed ones.
    archive.save(&sample(NOW - 1000, 10 * SCALE)).unwrap();
    let mut config = crate::profiles::paper_config(MarketPair::Openai).unwrap();
    config.set_initial_capital(10).unwrap();
    let mut state = Snapshot::new(config.clone()).unwrap();
    let initial = serde_json::to_value(&state).unwrap();
    let source = read_preload(&path.0, NOW).unwrap();
    assert_eq!(source.bars.len(), 98);
    assert_eq!(source.seconds.len(), 97);
    source.prepare(config, NOW).unwrap().apply(&mut state, NOW);

    assert_eq!(state.moving.trend(NOW, Direction::LighterShort), Some(Trend::Rising));
    assert_eq!(state.moving.trend(NOW, Direction::LighterLong), Some(Trend::Falling));
    assert!(strategy::entry_sampling_progress(&state, NOW).ready);
    let mut restored = serde_json::to_value(&state).unwrap();
    restored["moving"] = initial["moving"].clone();
    assert_eq!(restored, initial);

    // Keep the same best prices but leave only 200 units for either direction
    // in a single closed slot. A valid trend cannot replace a full-size book.
    let thin_at = start + 42 * FIVE - 1000;
    archive.db.execute("UPDATE seconds SET e_bids=substr(e_bids,1,16),
        e_asks=substr(e_asks,1,16) WHERE second=?1", [thin_at / 1000]).unwrap();
    let mut thin = Snapshot::new(state.config.clone()).unwrap();
    read_preload(&path.0, NOW).unwrap().prepare(thin.config.clone(), NOW).unwrap().apply(&mut thin, NOW);
    assert_eq!(thin.moving.trend(NOW, Direction::LighterShort), Some(Trend::Rising));
    assert!(!strategy::entry_sampling_progress(&thin, NOW).ready);
}
