//! One bounded, read-only snapshot at account startup. Never open a trading
//! ledger, call the archive writer or pass these quotes to execution workers.
use super::*;
use crate::openai_inventory::{Direction, moving::{Preload, WINDOW_BARS}};
use rusqlite::{OpenFlags, Row};

#[cfg(test)]
#[path = "preload_tests.rs"]
mod tests;

// The eight-hour clock ends at the most recent five-minute boundary.
// Depth also seeds the live partial slot. Trend needs one extra closing
// quote immediately before the window for its first hourly comparison.
const DEPTH_LIMIT: u64 = (WINDOW_BARS + 1) * FIVE / 1000;
const DEPTH_SQL: &str = "SELECT second,at_ms,l_received_ms,e_received_ms,l_bids,l_asks,e_bids,e_asks
    FROM seconds WHERE second BETWEEN ?1 AND ?2
    AND l_valid=1 AND e_valid=1 AND l_connected=1 AND e_connected=1
    ORDER BY second LIMIT ?3";

pub(crate) fn preload_path() -> Option<PathBuf> {
    PATH.get().cloned()
}

fn decode(bytes: &[u8]) -> Option<Vec<Level>> {
    if bytes.is_empty() || bytes.len() > 80 || bytes.len() % 16 != 0 { return None; }
    let mut levels = Vec::with_capacity(bytes.len() / 16);
    for chunk in bytes.chunks_exact(16) {
        let price = i64::from_le_bytes(chunk[..8].try_into().ok()?);
        let units = i64::from_le_bytes(chunk[8..].try_into().ok()?);
        if price <= 0 || units <= 0 { return None; }
        levels.push(Level { price: Decimal::new(price, 8), units });
    }
    Some(levels)
}

fn pair(row: &Row<'_>, now: u64) -> Option<(u64, [Book; 2])> {
    let at: u64 = row.get(1).ok()?;
    if at > now || at / 1000 != row.get::<_, u64>(0).ok()? { return None; }
    let book = |i: usize| {
        let b = Book {
            connected: true,
            received_ms: row.get(2 + i).ok()?,
            bids: decode(row.get_ref(4 + 2*i).ok()?.as_blob().ok()?)?,
            asks: decode(row.get_ref(5 + 2*i).ok()?.as_blob().ok()?)?,
        };
        // Archive flags alone are insufficient. Validate both original
        // timestamps and every price ladder as of the archived second.
        b.validate(at, FRESH_MS).ok()?;
        Some(b)
    };
    Some((at, [book(0)?, book(1)?]))
}

pub(crate) fn read_preload(path: &Path, now: u64) -> Result<Preload> {
    let mut db = Connection::open_with_flags(path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(Duration::from_millis(50))?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA cache_size=-2048;")?;
    let tx = db.transaction()?;
    let app: i64 = tx.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(app == APP_ID && version == 1, "unexpected OPENAI archive");

    let mut result = Preload::default();
    let mut depth = tx.prepare(DEPTH_SQL)?;
    let current = bucket(now, FIVE);
    let lower = current.saturating_sub(WINDOW_BARS * FIVE);
    let mut bars = tx.prepare("SELECT start_ms,bar FROM bars_5m WHERE start_ms BETWEEN ?1 AND ?2
        AND length(CAST(bar AS BLOB)) <= 1024 ORDER BY start_ms LIMIT ?3")?;
    let mut rows = bars.query(params![lower.saturating_sub(FIVE), current, WINDOW_BARS + 2])?;
    while let Some(row) = rows.next()? {
        let start: u64 = row.get(0)?;
        let Ok(raw) = row.get_ref(1)?.as_str() else { continue; };
        let Ok(bar) = serde_json::from_str::<Bar>(raw) else { continue; };
        let Some((last, close)) = bar.endpoint(start, now) else { continue; };
        // The endpoint must be backed by the same valid pair, even for
        // older hours outside the depth window. Never fill an absent bucket.
        let mut matches = depth.query(params![last / 1000, last / 1000, 1])?;
        let Some((at, books)) = matches.next()?.and_then(|r| pair(r, now)) else { continue; };
        if at != last { continue; }
        // Archive stores [short Lighter, short Entropy], the strategy
        // indexes [long Lighter, long Entropy]. Keep exact decimal prices.
        let prices = [Direction::LighterLong, Direction::LighterShort].map(|d| d.top_entry(&books));
        if prices == [Decimal::new(close[1], 8), Decimal::new(close[0], 8)] {
            result.bars.push((at, prices));
        }
    }

    let mut seconds = depth.query(params![lower / 1000, now / 1000, DEPTH_LIMIT])?;
    while let Some(row) = seconds.next()? {
        if let Some((at, books)) = pair(row, now) && at >= lower {
            result.seconds.push((at, books));
        }
    }
    Ok(result)
}
