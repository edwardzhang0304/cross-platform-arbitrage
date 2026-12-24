//! Bounded market observations owned by the strategy. The startup adapter
//! can supply validated public observations, never a database handle.
use super::*;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[path = "moving_preload.rs"]
mod preload;
pub(crate) use preload::Prepared;

#[path = "pullback.rs"]
pub(crate) mod pullback;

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
pub(crate) const WINDOW_BARS: u64 = 96;
const DIRECTIONS: [Direction; 2] = [Direction::LighterLong, Direction::LighterShort];

#[cfg(test)]
#[path = "moving_tests.rs"]
pub(crate) mod tests;

// Only for reconciling existing reservations, never a new entry signal.
pub(super) fn is_legacy_zone(level: usize) -> bool { matches!(level, 1000 | 1001) }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trend { Rising, Falling, Sideways }

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Band { low: Decimal, high: Decimal }

impl Band {
    fn merge(self, other: Self) -> Self {
        Self { low: self.low.min(other.low), high: self.high.max(other.high) }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MovingState {
    #[serde(skip)]
    highs: [pullback::Window; 2],
    bars: VecDeque<(u64, [Decimal; 2])>,
    // Full-size executable entry VWAPs, independently observed in each direction.
    ranges: VecDeque<(u64, [Option<Band>; 2])>,
    sampled_ms: Option<u64>,
}

impl MovingState {
    fn record(&mut self, now: u64, closes: [Decimal; 2], values: [Option<Decimal>; 2]) {
        for (window, value) in self.highs.iter_mut().zip(values) {
            window.record(now, value);
        }
        let bucket = now / BAR;
        if self.bars.back().is_some_and(|v| v.0 == bucket) { self.bars.pop_back(); }
        self.bars.push_back((bucket, closes));
        while self.bars.len() > WINDOW_BARS as usize + 2 { self.bars.pop_front(); }
        if self.ranges.back().is_none_or(|v| v.0 != bucket) {
            self.ranges.push_back((bucket, [None; 2]));
        }
        while self.ranges.len() > WINDOW_BARS as usize + 1 { self.ranges.pop_front(); }
        for (band, value) in self.ranges.back_mut().unwrap().1.iter_mut().zip(values) {
            if let Some(v) = value {
                let sample = Band { low: v, high: v };
                *band = Some(band.map_or(sample, |old| old.merge(sample)));
            }
        }
        self.sampled_ms = Some(now);
    }

    fn range(&self, now: u64, dir: Direction) -> Option<Band> {
        let first = (now / BAR).checked_sub(WINDOW_BARS)?;
        let mut series = self.ranges.iter().filter(|v| v.0 >= first);
        let mut result: Option<Band> = None;
        for i in first..now / BAR {
            let (bucket, values) = series.next()?;
            if *bucket != i { return None; }
            let b = values[dir.long()]?;
            result = Some(result.map_or(b, |r| r.merge(b)));
        }
        result
    }

    pub fn trend(&self, now: u64, dir: Direction) -> Option<Trend> {
        // Nine endpoints enclose eight hourly changes, aligned to closed 5m bars.
        let first = (now / BAR).checked_sub(WINDOW_BARS + 1)?;
        let mut series = self.bars.iter().filter(|p| p.0 >= first);
        let mut prices = [Decimal::ZERO; 9];
        for offset in 0..=WINDOW_BARS {
            let &(bucket, values) = series.next()?;
            if bucket != first + offset { return None; }
            if offset % 12 == 0 { prices[offset as usize / 12] = values[dir.long()]; }
        }
        let change = prices[8] - prices[0];
        let up = prices.windows(2).filter(|p| p[1] > p[0]).count();
        let down = prices.windows(2).filter(|p| p[1] < p[0]).count();
        Some(if up >= 6 && change >= Decimal::from(5) { Trend::Rising }
            else if down >= 6 && change <= Decimal::from(-5) { Trend::Falling }
            else { Trend::Sideways })
    }
}

pub(super) fn observe(s: &mut Snapshot, books: &[Book; 2], now: u64) {
    if !s.config.moving_spread { return; }
    if let Some(at) = s.moving.sampled_ms {
        if now < at { s.moving = MovingState::default(); s.pullback_peak = None; }
        else if now / 1000 == at / 1000 { return; }
    }
    if books.iter().any(|b| b.validate(now, s.config.book_max_age_ms).is_err()) { return; }
    let price = (books[0].mid().unwrap() + books[1].mid().unwrap()) / Decimal::TWO;
    let qty = s.config.common_units(s.config.group_notional, price).ok();
    let entries = DIRECTIONS.map(|dir| {
        let qty = qty?;
        execution::entry_quote(s, books, dir, qty, now, true).ok()?;
        dir.entry(books, qty).ok()
    });
    pullback::observe(s, now, entries[s.direction.long()]);
    s.moving.record(now, DIRECTIONS.map(|dir| dir.top_entry(books)), entries);
}

pub(super) fn progress(s: &Snapshot, now: u64) -> strategy::SamplingProgress {
    let end = now / BAR;
    // Only complete, consecutive buckets count. Never splice opposite sides.
    let count = |buckets: &mut dyn Iterator<Item=u64>| buckets.filter(|b| *b < end)
        .zip((0..end).rev()).take_while(|(b, expected)| b == expected).count() as u64;
    let covered = if s.lots.is_empty() {
        DIRECTIONS.map(|dir| count(&mut s.moving.ranges.iter().rev()
            .filter_map(|(b, values)| values[dir.long()].map(|_| *b)))).into_iter().max().unwrap_or(0)
    } else {
        count(&mut s.moving.bars.iter().rev().map(|v| v.0)).saturating_sub(1)
    }.min(WINDOW_BARS);
    strategy::SamplingProgress { covered_ms: covered * BAR, required_ms: WINDOW_BARS * BAR,
        continuity_active: false, ready: covered == WINDOW_BARS }
}

pub(super) fn first_window(s: &Snapshot, dir: Direction, now: u64)
    -> Option<(Decimal, Decimal, Option<Decimal>)> {
    let band = s.moving.range(now, dir)?;
    let width = band.high - band.low;
    let threshold = (width >= Decimal::from(8)).then(||
        s.config.entry_threshold(Decimal::ZERO).max(band.low + width * Decimal::new(8, 1)));
    Some((band.low, band.high, threshold))
}

pub(super) fn required(s: &Snapshot, dir: Direction, now: u64, level: usize) -> Option<Decimal> {
    let floor = s.config.entry_threshold(Decimal::ZERO);
    if s.lots.is_empty() {
        if level != 0 { return None; }
        return first_window(s, dir, now)?.2;
    }
    if is_legacy_zone(level) { return None; }
    if level == pullback::LEVEL { return Some(floor); }
    Some(s.required_entry_spread(Decimal::ZERO, level).max(floor))
}

/// Confirm a single winner and recheck it immediately before dispatch.
pub(super) fn candidate(s: &Snapshot, now: u64, dir: Direction,
    spread: Decimal, guarded: Decimal) -> Option<usize> {
    if s.lots.len() >= s.config.max_groups { return None; }
    let available = spread.min(guarded);
    let meets = |level| required(s, dir, now, level).is_some_and(|floor| available >= floor);
    if s.lots.is_empty() {
        return (s.anchor.is_none() && meets(0)).then_some(0);
    }
    if s.direction != dir { return None; }
    let trend = s.moving.trend(now, dir)?;
    if trend == Trend::Falling { return None; }
    if let Some(level) = s.next_grid_level().filter(|level| meets(*level)) {
        return Some(level);
    }
    if meets(pullback::LEVEL) && pullback::eligible(s, now, spread) {
        return Some(pullback::LEVEL);
    }
    if trend == Trend::Sideways && s.time_add_ready(now) && meets(s.config.max_groups) {
        return Some(s.next_time_level());
    }
    None
}
