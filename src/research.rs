//! Passive OPENAI archive. The archive worker owns its own SQLite connection,
//! clock and directory. It never submits orders, requests network data, opens
//! a trading ledger or waits for a market-feed lock.
mod opportunities;
mod preload;
pub(crate) use preload::{preload_path, read_preload};
mod series;
#[cfg(test)]
mod tests;

use crate::openai_inventory::{Book, Level, liquidation::Mark};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use serde_json::{Value, json};
use series::{Bar, DAY, FIVE, Series, bucket, oldest};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
    time::{Duration, Instant},
};

const FILE: &str = "openai-v1.sqlite";
const APP_ID: i64 = 0x43504152; // CPAR
const SCALE: i64 = 100_000_000;
const RESERVE: u64 = 2 * 1024 * 1024 * 1024;
const FRESH_MS: u64 = 1500;
type PricePair = [i64; 2];

fn ticks(price: Decimal) -> Option<i64> {
    let n = price.checked_mul(Decimal::from(SCALE))?;
    if n.fract().is_zero() {
        n.to_i64().filter(|n| *n > 0)
    } else {
        None
    }
}

// Each side is a variable-length sequence of up to five (price*1e8, units)
// signed 64-bit little-endian pairs. OPENAI uses 10,000 units per share.
fn encode(levels: &[Level]) -> Result<Vec<u8>> {
    let mut blob = Vec::with_capacity(80);
    for level in levels.iter().take(5) {
        blob.extend_from_slice(
            &ticks(level.price)
                .context("unrepresentable price")?
                .to_le_bytes(),
        );
        blob.extend_from_slice(&level.units.to_le_bytes());
    }
    Ok(blob)
}

pub(crate) struct Sample {
    at: u64,
    books: [Book; 2],
    marks: [Mark; 2],
}
impl Sample {
    fn capture() -> Option<Self> {
        let feed = crate::market_feed::existing_openai()?;
        Self::from_feed(&feed)
    }
    pub(crate) fn from_feed(feed: &crate::market_feed::PublicMarketFeed) -> Option<Self> {
        if feed.market != crate::openai_inventory::MarketPair::Openai {
            return None;
        }
        let books = {
            let current = feed.books.try_read().ok()?;
            current.each_ref().map(|book| Book {
                received_ms: book.received_ms,
                connected: book.connected,
                bids: book.bids.iter().take(5).cloned().collect(),
                asks: book.asks.iter().take(5).cloned().collect(),
            })
        };
        let marks = feed
            .marks
            .try_read()
            .ok()
            .map(|m| m.clone())
            .unwrap_or_default();
        Some(Self {
            at: crate::domain::now_ms(),
            books,
            marks,
        })
    }
    fn valid(&self) -> [bool; 2] {
        self.books
            .each_ref()
            .map(|book| book.validate(self.at, FRESH_MS).is_ok())
    }
    fn spreads(&self) -> Option<PricePair> {
        if self.valid() != [true, true] {
            return None;
        }
        let [l, e] = &self.books;
        Some([
            ticks(l.bids[0].price)? - ticks(e.asks[0].price)?,
            ticks(e.bids[0].price)? - ticks(l.asks[0].price)?,
        ])
    }
}

struct Archive {
    db: Connection,
    series: Series,
    last_ms: u64,
    day: u64,
}
impl Archive {
    fn open(path: &Path, now: u64) -> Result<Self> {
        let db = Connection::open(path)?;
        db.busy_timeout(Duration::ZERO)?;
        let app: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if app == 0 && version == 0 {
            let count: i64 =
                db.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))?;
            ensure!(count == 0, "unrecognized research database");
            let tx = db.unchecked_transaction()?;
            tx.execute_batch("CREATE TABLE seconds(
                second INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL,
                l_received_ms INTEGER, e_received_ms INTEGER, l_connected INTEGER, e_connected INTEGER,
                l_valid INTEGER, e_valid INTEGER, l_bids BLOB, l_asks BLOB, e_bids BLOB, e_asks BLOB,
                l_mark_e8 INTEGER, e_mark_e8 INTEGER, l_mark_ms INTEGER, e_mark_ms INTEGER,
                l_mark_connected INTEGER, e_mark_connected INTEGER);
                CREATE TABLE bars_5m(start_ms INTEGER PRIMARY KEY, bar TEXT NOT NULL);")?;
            tx.pragma_update(None, "application_id", APP_ID)?;
            tx.pragma_update(None, "user_version", 1)?;
            tx.commit()?;
        } else {
            ensure!(
                app == APP_ID && version == 1,
                "unknown research archive version"
            );
        }
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
            PRAGMA wal_autocheckpoint=512; PRAGMA cache_size=-2048; PRAGMA trusted_schema=OFF;",
        )?;
        let mut archive = Self {
            db,
            series: Series::default(),
            last_ms: 0,
            day: 0,
        };
        archive.prune(now)?;
        archive.last_ms = archive.db.query_row(
            "SELECT COALESCE((SELECT at_ms FROM seconds ORDER BY second DESC LIMIT 1),0)",
            [],
            |r| r.get(0),
        )?;
        // Read at most 90*288 compact bars, never millions of individual seconds.
        {
            let mut q=archive.db.prepare("SELECT start_ms,bar FROM bars_5m WHERE start_ms>=?1 AND start_ms<=?2 ORDER BY start_ms LIMIT 25920")?;
            let mut rows = q.query(params![oldest(now), now])?;
            while let Some(r) = rows.next()? {
                let start = r.get(0)?;
                let bar: Bar = serde_json::from_str(&r.get::<_, String>(1)?)?;
                ensure!(bar.valid(start), "invalid candle");
                archive.series.record(bar);
            }
        }
        archive.series.trim(now);
        Ok(archive)
    }
    fn prune(&mut self, now: u64) -> Result<()> {
        let day = bucket(now, DAY);
        if self.day == day {
            return Ok(());
        }
        let cutoff = oldest(now);
        // Reuse freed SQLite pages. Avoid long vacuum pauses or a second copy
        // of the entire database. Bound WAL growth even after a long absence.
        while self.db.execute("DELETE FROM seconds WHERE second IN (SELECT second FROM seconds WHERE second<?1 LIMIT 4096)",[cutoff/1000])? == 4096 {}
        self.db
            .execute("DELETE FROM bars_5m WHERE start_ms<?1", [cutoff])?;
        self.day = day;
        self.series.trim(now);
        Ok(())
    }
    fn save(&mut self, s: &Sample) -> Result<bool> {
        if s.at / 1000 <= self.last_ms / 1000 {
            return Ok(false);
        }
        self.prune(s.at)?;
        let [l, e] = &s.books;
        let [lm, em] = &s.marks;
        let [lv, ev] = s.valid();
        let tx = self.db.transaction()?;
        tx.execute("INSERT INTO seconds VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
            params![s.at/1000,s.at,l.received_ms,e.received_ms,l.connected,e.connected,lv,ev,
                encode(&l.bids)?,encode(&l.asks)?,encode(&e.bids)?,encode(&e.asks)?,
                lm.price.and_then(ticks),em.price.and_then(ticks),lm.received_ms,em.received_ms,lm.connected,em.connected])?;
        if let Some(spreads) = s.spreads() {
            self.series.record(Bar::new(s.at, spreads));
            let bar = self.series.five(s.at).context("missing bucket")?;
            tx.execute("INSERT INTO bars_5m(start_ms,bar) VALUES(?1,?2) ON CONFLICT(start_ms) DO UPDATE SET bar=excluded.bar",
                params![bucket(s.at,FIVE),serde_json::to_string(bar)?])?;
        }
        tx.commit()?;
        self.last_ms = s.at;
        self.series.trim(s.at);
        Ok(true)
    }
}

#[derive(Default)]
struct Published {
    chart: Option<Arc<Value>>,
    opportunities: Option<Arc<opportunities::History>>,
    last_ms: u64,
    phase: &'static str,
}
static CACHE: RwLock<Published> = RwLock::new(Published {
    chart: None,
    opportunities: None,
    last_ms: 0,
    phase: "idle",
});
static PATH: OnceLock<PathBuf> = OnceLock::new();

/// Only used by read-only monitoring. Never open SQLite from the web server.
pub fn candles() -> Value {
    let chart = CACHE.read().ok().and_then(|c| c.chart.clone());
    chart.map(|c| (*c).clone()).unwrap_or(Value::Null)
}

/// Both inputs have already been computed independently by the archive and
/// accounting workers. No database or market access on the status path.
pub fn opportunities(profit: &crate::openai_inventory::accounting::NetProfitAccounting, now: u64) -> Value {
    let history = CACHE.try_read().ok().and_then(|c| c.opportunities.clone());
    history.map_or_else(|| json!({"days":[]}), |h| h.report(profit, now))
}

pub fn status() -> Value {
    let last = CACHE
        .read()
        .ok()
        .map(|s| (s.phase, s.last_ms))
        .unwrap_or(("unavailable", 0));
    json!({"state":last.0,"last_sample_ms":last.1,"retention_days":90,
        "path":PATH.get().map(|p|p.to_string_lossy()),"depth":5})
}

fn publish(phase: &'static str, snapshot: Option<(&Archive, u64)>) {
    let update = snapshot.map(|(a, now)| (
        Arc::new(a.series.json(now)),
        Arc::new(opportunities::History::build(&a.series, now)),
        a.last_ms,
    ));
    if let Ok(mut state) = CACHE.write() {
        state.phase = phase;
        if let Some((chart, opportunities, last)) = update {
            state.chart = Some(chart);
            state.opportunities = Some(opportunities);
            state.last_ms = last;
        }
    }
}

#[cfg(windows)]
fn available(dir: &Path) -> Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut bytes = 0;
    // SAFETY: path is NUL terminated, the output lives across the call.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut bytes,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    ensure!(ok != 0, "cannot inspect archive disk");
    Ok(bytes)
}
#[cfg(not(windows))]
fn available(_dir: &Path) -> Result<u64> {
    anyhow::bail!("recorder requires Windows storage")
}

#[derive(Default)]
struct Recorder {
    archive: Option<Archive>,
    last_disk_check: Option<Instant>,
}
impl Recorder {
    fn poll(
        &mut self,
        path: &Path,
        now: u64,
        sample: Option<&Sample>,
        free: impl FnOnce(&Path) -> Result<u64>,
    ) -> Result<&'static str> {
        let dir = path.parent().context("archive directory")?;
        if self.archive.is_none()
            || self
                .last_disk_check
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(30))
        {
            std::fs::create_dir_all(dir)?;
            if free(dir)? < RESERVE {
                self.archive = None;
                return Ok("low_space");
            }
            self.last_disk_check = Some(Instant::now());
        }
        let mut changed = false;
        if self.archive.is_none() {
            self.archive = Some(Archive::open(path, now)?);
            changed = true;
        }
        let archive = self.archive.as_mut().context("archive unavailable")?;
        if archive.day != bucket(now, DAY) {
            archive.prune(now)?;
            changed = true;
        }
        let phase = if let Some(s) = sample {
            changed |= archive.save(s)?;
            if archive.last_ms > now {
                "clock"
            } else {
                "recording"
            }
        } else {
            "idle"
        };
        if changed {
            publish(phase, Some((archive, now)));
        }
        Ok(phase)
    }
}

fn worker(path: &Path) {
    let mut recorder = Recorder::default();
    loop {
        // Skip missed ticks instead of queuing or fabricating historical quotes.
        let delay = 1000 - crate::domain::now_ms() % 1000;
        std::thread::sleep(Duration::from_millis(delay));
        let sample = Sample::capture();
        if sample.is_none() && recorder.archive.is_none() && !path.exists() {
            continue;
        }
        let now = sample.as_ref().map_or_else(crate::domain::now_ms, |s| s.at);
        match recorder.poll(path, now, sample.as_ref(), available) {
            Ok(state) => {
                publish(state, None);
                if state == "low_space" {
                    std::thread::sleep(Duration::from_secs(29));
                }
            }
            Err(_) => {
                // Discard uncommitted in-memory bars before reopening. Never let
                // a full disk, bad archive or external lock reach the account actor.
                recorder = Recorder::default();
                publish("unavailable", None);
                std::thread::sleep(Duration::from_secs(29));
            }
        }
    }
}

pub fn start() {
    let Some(dir) = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    else {
        publish("unavailable", None);
        return;
    };
    let path = dir
        .join("Cross-Platform-Arbitrage")
        .join("research-data")
        .join(FILE);
    if PATH.set(path.clone()).is_err() {
        return;
    }
    if std::thread::Builder::new()
        .name("openai-archive".into())
        .spawn(move || {
            let _ = std::panic::catch_unwind(|| worker(&path));
            publish("unavailable", None);
        })
        .is_err()
    {
        publish("unavailable", None);
    }
}
