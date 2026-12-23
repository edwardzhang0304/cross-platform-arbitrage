//! Bounded market observations owned by the strategy. The startup adapter
//! can supply validated public observations, never a database handle.
use super::*;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[path = "moving_preload.rs"]
mod preload;
pub(crate) use preload::Prepared;

#[cfg(test)]
#[path = "moving_preload_tests.rs"]
pub(crate) mod preload_tests;

/// Validated public observations only. Bars are indexed by long venue,
/// with the last valid quote's timestamp, not the start of the bucket.
#[derive(Default)]
pub(crate) struct Preload {
    pub bars: Vec<(u64, [Decimal; 2])>,
    pub seconds: Vec<(u64, [Book; 2])>,
}

const BAR: u64 = 300_000;
const PEAK: u64 = 15 * 60_000;
const RANGE: u64 = 2 * 60 * 60_000;
pub(super) const FLAT_WAIT: u64 = 15 * 60_000;
// Outside the 0..20 grid and the legacy 20..25 time-add levels.
pub(super) const ZONE: usize = 1000;
pub(super) const REOPEN: usize = ZONE + 1;
#[cfg(test)]
#[path = "moving_tests.rs"]
pub(crate) mod tests;

pub(super) fn is_zone(level: usize) -> bool { matches!(level, ZONE | REOPEN) }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trend { Rising, Falling, Sideways }

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Extremes {
    // Monotone queues, discarding dominated samples rather than saving every tick.
    highs: VecDeque<(u64, Decimal)>,
    lows: VecDeque<(u64, Decimal)>,
}

impl Extremes {
    fn push(q: &mut VecDeque<(u64, Decimal)>, now: u64, value: Decimal, high: bool) {
        while q.back().is_some_and(|&(_, v)| if high { v <= value } else { v >= value }) {
            q.pop_back();
        }
        q.push_back((now, value));
    }
    fn expire(&mut self, now: u64) {
        for (q, window) in [(&mut self.highs, PEAK), (&mut self.lows, RANGE)] {
            while q.front().is_some_and(|(at, _)| now.saturating_sub(*at) >= window) {
                q.pop_front();
            }
        }
    }
    fn valid(q: &VecDeque<(u64, Decimal)>, now: u64, window: u64) -> Option<Decimal> {
        q.iter().find(|(at,_)| now >= *at && now - *at < window).map(|x|x.1)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MovingState {
    bars: VecDeque<(u64, [Decimal; 2])>,
    windows: [Extremes; 2],
    first_ms: Option<u64>,
    sampled_ms: Option<u64>,
    pub flat_until_ms: u64,
    // A fully retired range lot can be replaced once at the same or better spread.
    replacements: Vec<Decimal>,
}

impl MovingState {
    pub(super) fn reset_highs(&mut self) {
        for w in &mut self.windows { w.highs.clear(); }
    }
    pub(super) fn end_round(&mut self, now: u64) {
        self.reset_highs();
        self.replacements.clear();
        self.flat_until_ms = now.saturating_add(FLAT_WAIT);
    }
    pub(super) fn closed(&mut self, spread: Decimal, cap: usize) {
        if self.replacements.len() < cap { self.replacements.push(spread); }
    }
    pub(super) fn opened(&mut self, level: usize) {
        self.reset_highs();
        // One more held lot consumes at most one vacancy, even if a higher
        // priority grid or time signal won this wave.
        if !self.replacements.is_empty() {
            self.replacements.sort();
            if level == REOPEN { self.replacements.remove(0); } else { self.replacements.pop(); }
        }
    }

    fn record_bar(&mut self, now: u64, pair: [Decimal; 2]) {
        let bucket = now / BAR;
        if self.bars.back().is_some_and(|v|v.0 == bucket) { self.bars.pop_back(); }
        self.bars.push_back((bucket, pair));
        while self.bars.len() > 50 { self.bars.pop_front(); }
    }

    pub fn trend(&self, now: u64, dir: Direction) -> Option<Trend> {
        // Five hourly endpoints at 5-minute boundaries, 48 complete intervals.
        // Do not promote a partial or missing candle to a sideways signal.
        let last = (now / BAR).checked_sub(1)?;
        let first = last.checked_sub(48)?;
        let mut series = self.bars.iter().filter(|p|p.0 >= first);
        let mut prices = [Decimal::ZERO;5];
        for offset in 0..=48 {
            let &(bucket, values) = series.next()?;
            if bucket != first + offset { return None; }
            if offset % 12 == 0 { prices[offset as usize / 12] = values[dir.long()]; }
        }
        let change = prices[4] - prices[0];
        let up = prices.windows(2).filter(|p| p[1] > p[0]).count();
        let down = prices.windows(2).filter(|p| p[1] < p[0]).count();
        Some(if up >= 3 && change >= Decimal::from(5) { Trend::Rising }
            else if down >= 3 && change <= Decimal::from(-5) { Trend::Falling }
            else { Trend::Sideways })
    }

    fn observe(&mut self, config: &InventoryConfig, books: &[Book;2], now: u64) {
        if let Some(at) = self.sampled_ms {
            if now < at {
                self.first_ms = None;
                self.bars.clear();
                self.windows = Default::default();
            } else if now/1000 == at/1000 { return; }
        }
        for w in &mut self.windows { w.expire(now); }
        if books.iter().any(|b|b.validate(now,config.book_max_age_ms).is_err()) { return; }
        // Time offline cannot warm up a new peak window.
        if self.sampled_ms.is_none_or(|at| now.saturating_sub(at) > BAR) {
            self.first_ms = Some(now);
            self.reset_highs();
        }
        self.sampled_ms = Some(now);
        self.first_ms.get_or_insert(now);
        let dirs = [Direction::LighterLong, Direction::LighterShort];
        self.record_bar(now, dirs.map(|d|d.top_entry(books)));
    }
}


/// The entry and exit sides are opposite walks of the same two books.
/// Use the VWAP to detect price movement, the bounded limit for profitability.
/// A worse slippage tier alone must not look like a pullback.
pub(super) fn observe(s: &mut Snapshot, books: &[Book; 2], now: u64) {
    if !s.config.moving_spread { return; }
    s.moving.observe(&s.config, books, now);
    if books.iter().any(|b|b.validate(now,s.config.book_max_age_ms).is_err()) { return; }
    let price = (books[0].mid().unwrap() + books[1].mid().unwrap()) / Decimal::TWO;
    let Ok(qty) = s.config.common_units(s.config.group_notional, price) else { return; };
    for dir in [Direction::LighterLong, Direction::LighterShort] {
        let Ok(quote) = execution::entry_quote(s, books, dir, qty, now, true) else { continue; };
        let Ok(entry) = dir.entry(books, qty) else { continue; };
        let windows = &mut s.moving.windows;
        Extremes::push(&mut windows[dir.long()].highs, now, entry, true);
        Extremes::push(&mut windows[dir.short()].lows, now, -quote.spread, false);
    }
}

pub(super) fn progress(s: &Snapshot, now: u64) -> strategy::SamplingProgress {
    let fresh = s.moving.sampled_ms.is_some_and(|at| at <= now && now - at <= 2_000);
    let covered = s.moving.first_ms.filter(|_|fresh).and_then(|t|now.checked_sub(t)).unwrap_or(0).min(PEAK);
    strategy::SamplingProgress {covered_ms: covered, required_ms: PEAK,
        continuity_active: false, ready: covered == PEAK}
}

fn zone_floor(s: &Snapshot, dir: Direction, now: u64, level: usize) -> Option<Decimal> {
    let floor = s.remaining_time_floor()?;
    let bottom = Extremes::valid(&s.moving.windows[dir.long()].lows, now, RANGE)?;
    let room = Decimal::from(8);
    let band = if level == REOPEN {
        (*s.moving.replacements.iter().min()?).max(floor)
    } else { floor + room };
    Some(band.max(bottom + room).max(s.config.entry_threshold(Decimal::ZERO)))
}

pub(super) fn required(s: &Snapshot, dir: Direction, now: u64, level: usize) -> Option<Decimal> {
    if is_zone(level) { zone_floor(s, dir, now, level) }
    else { Some(s.required_entry_spread(Decimal::ZERO, level).max(s.config.entry_threshold(Decimal::ZERO))) }
}

/// Pure selection shared by the continuous confirmation and dispatch recheck.
/// Returns exactly one level. Active orders still use the ordinary execution path.
pub(super) fn candidate(s: &Snapshot, books: &[Book; 2], now: u64, dir: Direction,
    qty: i64, guarded: Decimal) -> Option<usize> {
    if !progress(s, now).ready || s.lots.len() >= s.config.max_groups { return None; }
    let high = Extremes::valid(&s.moving.windows[dir.long()].highs, now, PEAK)?;
    let spread = dir.entry(books, qty).ok()?;
    if spread > high - Decimal::ONE { return None; }
    let available = spread.min(guarded);
    let meets = |level| required(s,dir,now,level).is_some_and(|floor| available >= floor);
    if s.lots.is_empty() {
        return (s.anchor.is_none() && now >= s.moving.flat_until_ms && meets(0)).then_some(0);
    }
    if s.direction != dir { return None; }
    let trend = s.moving.trend(now,dir)?;
    if trend == Trend::Falling { return None; }
    if let Some(level) = s.next_grid_level().filter(|level|meets(*level)) {
        return Some(level);
    }
    if trend != Trend::Sideways { return None; }
    if meets(REOPEN) { return Some(REOPEN); }
    if meets(ZONE) { return Some(ZONE); }
    if s.time_add_ready(now) && meets(s.config.max_groups) { return Some(s.next_time_level()); }
    None
}
