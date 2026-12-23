//! Archive chart data only. Store the two executable directions separately;
//! closing either direction is the negative of opening the other one.
use super::{PricePair, SCALE};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) const FIVE: u64 = 300_000;
const HOUR: u64 = 3_600_000;
pub(super) const DAY: u64 = 24 * HOUR;
const OFFSET: u64 = 8 * HOUR;
const PERIODS: [(&str, u64, u64); 4] = [
    ("5m", FIVE, 96),
    ("1h", HOUR, 96),
    ("4h", 4 * HOUR, 96),
    ("1d", DAY, 90),
];

pub(super) fn bucket(at: u64, duration: u64) -> u64 {
    at.saturating_sub((at % duration + OFFSET % duration) % duration)
}
pub(super) fn oldest(at: u64) -> u64 {
    bucket(at, DAY).saturating_sub(89 * DAY)
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq)]
pub(super) struct Bar {
    first: u64,
    last: u64,
    n: u64,
    gap: bool,
    open: PricePair,
    high: PricePair,
    low: PricePair,
    close: PricePair,
}
impl Bar {
    pub(super) fn new(at: u64, price: PricePair) -> Self {
        Self {
            first: at,
            last: at,
            n: 1,
            gap: false,
            open: price,
            high: price,
            low: price,
            close: price,
        }
    }

    fn append(&mut self, next: Self) {
        self.gap |= next.gap || next.first / 1000 > self.last / 1000 + 1;
        self.last = next.last;
        self.n += next.n;
        for i in 0..2 {
            self.high[i] = self.high[i].max(next.high[i]);
            self.low[i] = self.low[i].min(next.low[i]);
        }
        self.close = next.close;
    }

    fn as_json(&self, start: u64, end: u64) -> Value {
        let bar = |idx: usize, invert: bool| {
            let price =
                |x: PricePair| x[idx] as f64 * if invert { -1.0 } else { 1.0 } / SCALE as f64;
            json!({"open":price(self.open),"close":price(self.close),
                "high":price(if invert {self.low} else {self.high}),
                "low":price(if invert {self.high} else {self.low}),
                "first_ms":self.first,"last_ms":self.last,"samples":self.n,
                "incomplete":self.gap || self.first.saturating_sub(start)>2500 || end.saturating_sub(self.last)>2500})
        };
        json!({"time_ms":start,"shortL":bar(0,false),"shortE":bar(1,false),
            "closeL":bar(1,true),"closeE":bar(0,true)})
    }
    pub(super) fn valid(&self, start: u64) -> bool {
        self.n > 0
            && self.n <= 300
            && self.first <= self.last
            && bucket(self.first, FIVE) == start
            && bucket(self.last, FIVE) == start
    }

    pub(super) fn endpoint(&self, start: u64, now: u64) -> Option<(u64, PricePair)> {
        if !self.valid(start) || self.last > now { return None; }
        let span = self.last / 1000 - self.first / 1000 + 1;
        if self.n > span || self.gap != (self.n < span) { return None; }
        for i in 0..2 {
            if self.low[i] > self.open[i].min(self.close[i])
                || self.high[i] < self.open[i].max(self.close[i]) { return None; }
        }
        Some((self.last, self.close))
    }
}

#[derive(Default)]
pub(super) struct Series {
    sets: [BTreeMap<u64, Bar>; 4],
    // Only these extrema and closes are needed outside the chart's 8h window.
    // Keep them independent so the public candle payload stays small.
    pub(super) ranges: BTreeMap<u64, (PricePair, PricePair)>,
    // Immutable part of each longer candle before the current five-minute slot.
    prefixes: [Option<Bar>; 3],
}
impl Series {
    // Both replayed 5m bars and incoming seconds pass through the same 5m base.
    // Replace the forming suffix, never append its previous samples twice.
    pub(super) fn record(&mut self, bar: Bar) {
        let start = bucket(bar.first, FIVE);
        let new_slot = !self.sets[0].contains_key(&start);
        let five = *self.sets[0].entry(start).and_modify(|b| b.append(bar)).or_insert(bar);
        self.ranges.insert(start, (five.high, five.close));
        for (i, (_, width, _)) in PERIODS.iter().copied().enumerate().skip(1) {
            let parent = bucket(start, width);
            if new_slot {
                self.prefixes[i - 1] = self.sets[i].get(&parent).copied();
            }
            let merged = self.prefixes[i - 1].map_or(five, |mut prefix| {
                prefix.append(five);
                prefix
            });
            self.sets[i].insert(parent, merged);
        }
    }
    pub(super) fn five(&self, at: u64) -> Option<&Bar> {
        self.sets[0].get(&bucket(at, FIVE))
    }
    pub(super) fn trim(&mut self, now: u64) {
        let cutoff = bucket(now, DAY).saturating_sub(6 * DAY);
        while self.ranges.first_key_value().is_some_and(|(t, _)| *t < cutoff) {
            self.ranges.pop_first();
        }
        for (set, (_, width, count)) in self.sets.iter_mut().zip(PERIODS) {
            // Include the prefix of the oldest hour overlapped by live quotes.
            // The UI still displays just 96 slots. Only up to 12 extra are sent.
            let start = if width == FIVE {
                bucket(now.saturating_sub(count * FIVE), HOUR)
            } else {
                bucket(now, width).saturating_sub((count - 1) * width)
            };
            while set.first_key_value().is_some_and(|(t, _)| *t < start) {
                set.pop_first();
            }
        }
    }
    pub(super) fn json(&self, now: u64) -> Value {
        Value::Object(
            self.sets
                .iter()
                .zip(PERIODS)
                .map(|(set, (name, width, _))| {
                    let bars = set
                        .iter()
                        .map(|(&t, b)| b.as_json(t, now.min(t + width)))
                        .collect();
                    (name.into(), Value::Array(bars))
                })
                .collect(),
        )
    }
}
