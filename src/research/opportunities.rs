//! Read-only 5m chart statistics. Price moves at the top of the book are
//! observations, not a projection of executable volume or trading returns.
use super::{DAY, FIVE, SCALE, Series, bucket};
use crate::openai_inventory::accounting::NetProfitAccounting;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[cfg(test)]
#[path = "opportunities_tests.rs"]
mod tests;

const ENTRY: i64 = 5 * SCALE;
const MOVE: i64 = 8 * SCALE;
const REBOUND: i64 = SCALE;

fn day(ms: u64) -> u64 {
    ms.saturating_add(8 * 3_600_000) / DAY
}

struct Wave {
    day: u64,
    short: usize,
    from: u64,
    until: u64,
    ended: bool,
}

#[derive(Default)]
struct Track {
    peak: Option<(u64, i64)>,
    active: Option<(usize, i64)>,
}

#[derive(Default)]
pub(super) struct History {
    days: Vec<u64>,
    waves: Vec<Wave>,
}

impl History {
    pub(super) fn build(series: &Series, now: u64) -> Self {
        let mut result = Self::default();
        let mut tracks = [Track::default(), Track::default()];
        let mut previous_end = 0;
        let start = bucket(now, DAY).saturating_sub(6 * DAY);
        for (&t, &(high, close)) in series.ranges.range(start..=now) {
            let date = day(t);
            if result.days.last() != Some(&date) {
                result.days.push(date);
            }
            let end = t.saturating_add(FIVE);
            if end > now { break; }
            if t != previous_end {
                // A missing candle can hide both a recovery and a new peak.
                // Leave the preceding wave unresolved; never join the gap.
                tracks = [Track::default(), Track::default()];
            }
            previous_end = end;
            for (short, track) in tracks.iter_mut().enumerate() {
                // Opening the opposite direction negates the closing spread.
                let low = high[1 - short].saturating_neg();
                if let Some((index, trough)) = track.active {
                    let wave = &mut result.waves[index];
                    wave.until = end;
                    let last = close[1 - short].saturating_neg();
                    if last.saturating_sub(trough) < REBOUND {
                        track.active = Some((index, trough.min(low)));
                        continue;
                    }
                    wave.ended = true;
                    track.active = None;
                } else if let Some((from, peak)) = track.peak
                    && peak.saturating_sub(low) >= MOVE
                {
                    track.active = Some((result.waves.len(), low));
                    track.peak = None;
                    result.waves.push(Wave { day: date, short, from, until: end, ended: false });
                    continue;
                }
                // Only test this opening high against a *later* candle.
                // The rebound candle belongs to the old exit window only.
                if high[short] >= ENTRY && track.peak.is_none_or(|(_, p)| high[short] > p) {
                    track.peak = Some((end, high[short]));
                }
            }
        }
        result
    }

    pub(super) fn report(&self, profit: &NetProfitAccounting, now: u64) -> Value {
        let today = day(now);
        let mut days: BTreeMap<_, _> = self.days.iter().copied()
            .filter(|d| (today.saturating_sub(6)..=today).contains(d))
            .map(|d| (d, [0u32; 3])).collect();
        for w in &self.waves {
            let Some(counts) = days.get_mut(&w.day) else { continue; };
            // Half-open windows never overlap for a given direction, so a
            // paired sale can match at most once, even at a candle boundary.
            let matched = profit.profitable_closes.as_ref().map(|sides| {
                let times = &sides[w.short];
                times.get(times.partition_point(|&ms| ms < w.from)).is_some_and(|&ms| ms < w.until)
            });
            match matched {
                Some(true) => counts[0] += 1,
                Some(false) if w.ended => counts[1] += 1,
                _ => counts[2] += 1,
            }
        }
        let rows: Vec<_> = days.into_iter().map(|(day, [captured, missed, pending])| {
            json!({"day":day, "total":captured+missed+pending,
                "captured":captured, "missed":missed, "pending":pending})
        }).collect();
        json!({"days": rows})
    }
}
