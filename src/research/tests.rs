use super::*;

const MIDNIGHT: u64 = 20_000 * DAY - 8 * 3_600_000;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("archive-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir.join(FILE))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}

fn fixture(at: u64, premium: i64) -> Sample {
    let sides = |best: i64, step: i64| {
        (0..8)
            .map(|i| Level {
                price: Decimal::new(best + i * step, 2),
                units: 100 + i,
            })
            .collect()
    };
    let book = |best: i64| Book {
        received_ms: at - 100,
        connected: true,
        bids: sides(best, -1),
        asks: sides(best + 50, 1),
    };
    let mark = Mark {
        price: Some(Decimal::new(1320, 0)),
        received_ms: at - 150,
        connected: true,
    };
    Sample {
        at,
        books: [book(132000 + premium * 100), book(132000)],
        marks: [mark.clone(), mark],
    }
}
fn count(a: &Archive) -> u64 {
    a.db.query_row("SELECT count(*) FROM seconds", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn five_levels_both_venues_one_row_each_second_and_missing_levels_are_not_padded() {
    let path = Fixture::new();
    let mut a = Archive::open(&path.0, MIDNIGHT).unwrap();
    let mut s = fixture(MIDNIGHT, 48);
    s.books[1].asks.truncate(2);
    assert!(a.save(&s).unwrap());
    assert!(!a.save(&fixture(MIDNIGHT + 999, 501)).unwrap());
    assert!(!a.save(&fixture(MIDNIGHT - 1000, 501)).unwrap());
    assert_eq!(count(&a), 1);
    let blobs: [Vec<u8>; 4] =
        a.db.query_row("SELECT l_bids,l_asks,e_bids,e_asks FROM seconds", [], |r| {
            Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?])
        })
        .unwrap();
    assert_eq!(blobs.each_ref().map(Vec::len), [80, 80, 80, 32]);
    assert_eq!(
        i64::from_le_bytes(blobs[0][0..8].try_into().unwrap()),
        1368 * SCALE
    );
    assert_eq!(
        i64::from_le_bytes(blobs[0][72..80].try_into().unwrap()),
        104
    );
    assert_eq!(
        i64::from_le_bytes(blobs[3][16..24].try_into().unwrap()),
        132051 * SCALE / 100
    );
    let mark: i64 =
        a.db.query_row("SELECT l_mark_e8 FROM seconds", [], |r| r.get(0))
            .unwrap();
    assert_eq!(mark, 1320 * SCALE);
}

#[test]
fn missing_stale_crossed_disconnected_quotes_are_flagged_and_never_become_prices() {
    let path = Fixture::new();
    let mut a = Archive::open(&path.0, MIDNIGHT).unwrap();
    for n in 0..4 {
        let mut s = fixture(MIDNIGHT + 1000 * n, 130);
        match n {
            0 => s.books[1].bids.clear(),
            1 => s.books[1].received_ms = s.at - FRESH_MS - 1,
            2 => s.books[1].asks[0].price = Decimal::ONE,
            _ => s.books[1].connected = false,
        }
        assert!(a.save(&s).unwrap());
    }
    assert_eq!(count(&a), 4);
    let valid: i64 =
        a.db.query_row("SELECT sum(e_valid) FROM seconds", [], |r| r.get(0))
            .unwrap();
    assert_eq!(valid, 0);
    assert_eq!(a.series.json(MIDNIGHT + 4000)["5m"], json!([]));
}

#[test]
fn four_periods_keep_exact_signed_extremes_and_samples_across_a_restart() {
    let dir = Fixture::new();
    let at = MIDNIGHT;
    let before = {
        let mut a = Archive::open(&dir.0, at).unwrap();
        for (t, spread) in [(0, 43), (1000, -7), (2000, 55), (3000, 49)] {
            assert!(a.save(&fixture(at + t, spread)).unwrap());
        }
        a.series.json(at + 3000)
    };
    let mut a = Archive::open(&dir.0, at + 3000).unwrap();
    assert_eq!(before, a.series.json(at + 3000));
    assert!(!a.save(&fixture(at + 3100, 500)).unwrap());
    for period in ["5m", "1h", "4h", "1d"] {
        let c = &before[period][0];
        assert_eq!(c["time_ms"], at);
        let b = &c["shortL"];
        assert_eq!(b["samples"], 4);
        assert_eq!(b["open"], 42.5);
        assert_eq!(b["low"], -7.5);
        assert_eq!(b["high"], 54.5);
        assert_eq!(b["close"], 48.5);
        assert_eq!(c["closeE"]["high"], 7.5);
        assert_eq!(c["closeE"]["low"], -54.5);
        assert_eq!(c["shortE"]["high"], 6.5);
        assert_eq!(c["closeL"]["close"], 49.5);
        assert_eq!(b["incomplete"], false);
    }
    a.save(&fixture(at + 5000, 58)).unwrap();
    a.save(&fixture(at + FIVE, 47)).unwrap();
    a.save(&fixture(at + 3_600_000, 42)).unwrap();
    a.save(&fixture(at + 4 * 3_600_000, 7)).unwrap();
    let now = at + 4 * 3_600_000;
    let c = a.series.json(now);
    assert_eq!(c["5m"][0]["shortL"]["incomplete"], true);
    assert_eq!(c["5m"].as_array().unwrap().len(), 4);
    assert_eq!(c["1h"].as_array().unwrap().len(), 3);
    assert_eq!(c["4h"].as_array().unwrap().len(), 2);
    assert_eq!(c["1d"][0]["shortL"]["samples"], 8);
    drop(a);
    assert_eq!(c, Archive::open(&dir.0, now).unwrap().series.json(now));
}

#[test]
fn beijing_midnight_rotates_only_archive_rows_and_restores_90_calendar_days() {
    let dir = Fixture::new();
    let mut a = Archive::open(&dir.0, MIDNIGHT - 1000).unwrap();
    assert_eq!(oldest(MIDNIGHT), MIDNIGHT - 89 * DAY);
    for n in 0..91 {
        a.save(&fixture(MIDNIGHT - 1000 + n * DAY, 40)).unwrap();
    }
    assert_eq!(count(&a), 90);
    drop(a);
    let now = MIDNIGHT + 90 * DAY;
    let mut a = Archive::open(&dir.0, now).unwrap();
    assert_eq!(count(&a), 89);
    a.save(&fixture(now, 45)).unwrap();
    let c = a.series.json(now);
    assert_eq!(c["1d"].as_array().unwrap().len(), 90);
    assert_eq!(c["1d"][0]["time_ms"], oldest(now));
    assert_eq!(c["1d"][89]["time_ms"], now);
    assert_eq!(c["1h"].as_array().unwrap().len(), 5);
    assert_eq!(c["5m"].as_array().unwrap().len(), 2);
    let bars: u64 =
        a.db.query_row("SELECT COUNT(*) FROM bars_5m", [], |r| r.get(0))
            .unwrap();
    assert_eq!(bars, 90);
}

#[test]
fn low_space_and_write_failures_never_use_the_trading_database() {
    let dir = Fixture::new();
    let mut recorder = Recorder::default();
    let s = fixture(MIDNIGHT, 50);
    assert_eq!(
        recorder
            .poll(&dir.0, s.at, Some(&s), |_| Ok(RESERVE - 1))
            .unwrap(),
        "low_space"
    );
    assert!(!dir.0.exists());
    assert!(
        recorder
            .poll(&dir.0, s.at, Some(&s), |_| anyhow::bail!(
                "disk probe failed"
            ))
            .is_err()
    );
    assert!(!dir.0.exists());
    assert_eq!(
        recorder
            .poll(&dir.0, s.at, Some(&s), |_| Ok(RESERVE))
            .unwrap(),
        "recording"
    );
    let a = recorder.archive.as_ref().unwrap();
    assert_eq!(count(a), 1);
    a.db.execute_batch("PRAGMA query_only=ON").unwrap();
    let s2 = fixture(MIDNIGHT + 1000, 90);
    assert!(
        recorder
            .poll(&dir.0, s2.at, Some(&s2), |_| Ok(RESERVE))
            .is_err()
    );
    drop(recorder);
    assert_eq!(count(&Archive::open(&dir.0, s2.at).unwrap()), 1);
    let unrelated = dir.0.with_file_name("inventory.sqlite");
    let db = Connection::open(&unrelated).unwrap();
    db.execute_batch("CREATE TABLE state(body TEXT); INSERT INTO state VALUES('untouched')")
        .unwrap();
    assert!(Archive::open(&unrelated, s.at).is_err());
    let body: String = db
        .query_row("SELECT body FROM state", [], |r| r.get(0))
        .unwrap();
    assert_eq!(body, "untouched");
}

#[test]
fn failed_candle_update_rolls_back_that_second_and_reopens_cleanly() {
    let dir = Fixture::new();
    let mut a = Archive::open(&dir.0, MIDNIGHT).unwrap();
    a.save(&fixture(MIDNIGHT, 10)).unwrap();
    a.db.execute_batch("CREATE TEMP TRIGGER fail_update BEFORE UPDATE ON bars_5m BEGIN SELECT RAISE(ABORT,'synthetic failure'); END").unwrap();
    assert!(a.save(&fixture(MIDNIGHT + 1000, 1000)).is_err());
    assert_eq!(count(&a), 1);
    drop(a);
    let mut a = Archive::open(&dir.0, MIDNIGHT + 2000).unwrap();
    a.save(&fixture(MIDNIGHT + 2000, 20)).unwrap();
    let c = a.series.json(MIDNIGHT + 2000);
    assert_eq!(c["5m"][0]["shortL"]["high"], 19.5);
    assert_eq!(c["5m"][0]["shortL"]["samples"], 2);
}

#[test]
fn growing_five_minute_bar_rolls_up_once_even_with_gaps_and_restarts() {
    let dir = Fixture::new();
    let hour = 3_600_000;
    let at = MIDNIGHT + 5 * hour;
    let mut a = Archive::open(&dir.0, at).unwrap();
    let samples = [(0, 20), (1, 72), (300, 22), (302, -4), (3599, 16), (3600, 40)];
    for (i, (second, spread)) in samples.into_iter().enumerate() {
        let now = at + second * 1000;
        a.save(&fixture(now, spread)).unwrap();
        let c = a.series.json(now);
        for period in ["1h", "4h", "1d"] {
            let total: u64 = c[period].as_array().unwrap().iter()
                .map(|b| b["shortL"]["samples"].as_u64().unwrap()).sum();
            assert_eq!(total, (i + 1) as u64);
        }
        drop(a);
        a = Archive::open(&dir.0, now).unwrap();
        assert_eq!(c, a.series.json(now));
    }
    // At 13:59 the 05:00 prefix is outside the displayed 96 five-minute slots.
    let now = MIDNIGHT + 14 * hour - 1;
    a.save(&fixture(now, 30)).unwrap();
    let c = a.series.json(now);
    assert_eq!(c["5m"][0]["time_ms"], at);
    assert_eq!(c["1h"][0]["shortL"]["samples"], 5);
    for period in ["1h", "4h", "1d"] {
        let b = &c[period][0]["shortL"];
        assert_eq!(b["high"], 71.5);
        assert_eq!(b["low"], -4.5);
        assert_eq!(b["incomplete"], true);
        assert_eq!(c[period][0]["closeE"]["high"], 4.5);
    }
    a.save(&fixture(now + 1, 10)).unwrap();
    let c = a.series.json(now + 1);
    assert_eq!(c["5m"][0]["time_ms"], at + hour);
    assert_eq!(c["1h"][0]["shortL"]["high"], 71.5);
    assert_eq!(c["1d"][0]["shortL"]["samples"], 8);
    drop(a);
    assert_eq!(c, Archive::open(&dir.0, now + 1).unwrap().series.json(now + 1));
}
