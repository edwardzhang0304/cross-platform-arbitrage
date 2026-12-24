//! Warm only the market observation windows. No historical observation
//! is routed through evaluate(), the live books, or an order confirmation.
use super::*;
use std::collections::BTreeMap;

pub(crate) struct Prepared {
    at: u64,
    history: MovingState,
    closes: Vec<(u64, [Decimal; 2])>,
}

impl Preload {
    /// Runs on the reader thread. Reuse the exact quote, quantity, guard and
    /// expiry math of the running strategy against an empty, in-memory state.
    pub(crate) fn prepare(self, config: InventoryConfig, at: u64) -> anyhow::Result<Prepared> {
        anyhow::ensure!(config.market == MarketPair::Openai && config.moving_spread,
            "unexpected preload profile");
        let mut replay = Snapshot::new(config)?;
        for (ms, books) in self.seconds {
            if ms >= at || at / BAR - ms / BAR > WINDOW_BARS ||
                replay.moving.sampled_ms.is_some_and(|last| ms / 1000 <= last / 1000) {
                continue;
            }
            observe(&mut replay, &books, ms);
        }
        // Do not synthesize a missing trend candle from an arbitrary second.
        let mut history = replay.moving;
        history.bars.clear();
        let closes = self.bars.into_iter().filter(|(ms,_)| {
            *ms <= at && at / BAR - ms / BAR <= WINDOW_BARS + 1
        }).collect();
        Ok(Prepared { at, history, closes })
    }
}

impl Prepared {
    /// Merge once on the account actor. Its own samples take precedence,
    /// including quotes received while the startup worker was reading.
    pub(crate) fn apply(self, state: &mut Snapshot, now: u64) {
        if !state.config.moving_spread || state.config.market != MarketPair::Openai
            || self.at > now || now - self.at > BAR || state.pending.is_some()
            || state.deferred_rules_recovery || state.live_orphan.is_some()
            || state.entry_confirmations.iter().chain(&state.time_entry_confirmations).any(Option::is_some)
            || emergency_exit::active(state) || state.moving.sampled_ms.is_some_and(|ms|ms>now) {
            return;
        }
        let old = self.history;
        let live = &mut state.moving;
        let start = (now / BAR).saturating_sub(WINDOW_BARS + 1);
        let mut bars = live.bars.iter().copied()
            .filter(|(bucket,_)| (start..=now / BAR).contains(bucket))
            .collect::<BTreeMap<_,_>>();
        for (ms, prices) in self.closes {
            let bucket = ms / BAR;
            if bucket < start { continue; }
            // The last persisted bucket may have been only partly observed
            // when this account stopped. Prefer the newer close in that case.
            if live.sampled_ms.is_some_and(|t| t / BAR == bucket && t < ms) {
                bars.insert(bucket, prices);
            } else {
                bars.entry(bucket).or_insert(prices);
            }
        }
        live.bars = bars.into_iter().collect();

        let first = (now / BAR).saturating_sub(WINDOW_BARS);
        // Historical highs only supply the comparison window. Never use
        // them to arm a live entry or to advance a confirmation timer.
        for (i, archived) in old.highs.into_iter().enumerate() {
            live.highs[i].merge(archived, &live.ranges, &old.ranges, i, now);
        }
        let mut ranges = live.ranges.iter().copied()
            .filter(|(bucket,_)| (first..=now / BAR).contains(bucket))
            .collect::<BTreeMap<_,_>>();
        for (bucket, values) in old.ranges {
            if bucket < first { continue; }
            let row = ranges.entry(bucket).or_insert([None; 2]);
            for (dest, src) in row.iter_mut().zip(values) {
                if let Some(band) = src {
                    *dest = Some(dest.map_or(band, |v| v.merge(band)));
                }
            }
        }
        live.ranges = ranges.into_iter().collect();
        live.sampled_ms = live.sampled_ms.max(old.sampled_ms);
    }
}
