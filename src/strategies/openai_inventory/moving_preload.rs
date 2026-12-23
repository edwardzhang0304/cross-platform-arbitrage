//! Warm only the three market observation windows. No historical observation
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
            if ms >= at || at - ms > RANGE + BAR ||
                replay.moving.sampled_ms.is_some_and(|last| ms / 1000 <= last / 1000) {
                continue;
            }
            observe(&mut replay, &books, ms);
        }
        // Do not synthesize a missing trend candle from an arbitrary second.
        let mut history = replay.moving;
        history.bars.clear();
        let closes = self.bars.into_iter().filter(|(ms,_)| {
            *ms <= at && at / BAR - ms / BAR <= 49
        }).collect();
        Ok(Prepared { at, history, closes })
    }
}

fn merge_extremes(
    dest: &mut VecDeque<(u64, Decimal)>, source: VecDeque<(u64, Decimal)>,
    now: u64, cutoff: u64, high: bool, covered: Option<(u64, u64)>,
) {
    let mut points = source.into_iter().filter(|(ms,_)| {
        *ms > cutoff && *ms <= now &&
            !covered.is_some_and(|(start,end)| (start / 1000..=end / 1000).contains(&(ms / 1000)))
    }).map(|v| (v.0 / 1000, v)).collect::<BTreeMap<_,_>>();
    // Never discard a live quote on a tie. Rebuild the monotone queue in
    // chronological order so expiring its front still reveals the next extreme.
    points.extend(dest.drain(..).map(|v| (v.0 / 1000, v)));
    for (ms, price) in points.into_values() {
        Extremes::push(dest, ms, price, high);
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
        let start = (now / BAR).saturating_sub(49);
        let covered = live.first_ms.zip(live.sampled_ms);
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

        let Some(last) = old.sampled_ms else { return; };
        // Time offline cannot fill a gap. A short history contributes only
        // the coverage it actually has. Preserve longer uninterrupted runs.
        let connected = now - last <= BAR && live.first_ms.is_none_or(|first| first <= last.saturating_add(BAR));
        if connected {
            let first = old.first_ms.unwrap_or(last);
            let prior = covered.filter(|(_,end)| end.saturating_add(BAR) >= first);
            if prior.is_none() { live.reset_highs(); }
            live.first_ms = Some(prior.map_or(first, |(begin,_)| begin.min(first)));
            live.sampled_ms = Some(last.max(live.sampled_ms.unwrap_or(0)));
        }
        // Opening or reducing inventory consumes the peak. Older fills and
        // old flat rounds can never be the source of a second entry signal.
        let consumed = state.last_action_ms.max(live.flat_until_ms.saturating_sub(FLAT_WAIT))
            .max(state.last_open_completed.map_or(0, |(ms,_)| ms))
            .max(state.lots.iter().map(|l| l.opened_ms).max().unwrap_or(0));
        for (dest, src) in live.windows.iter_mut().zip(old.windows) {
            dest.expire(now);
            if connected {
                let floor = now.saturating_sub(PEAK).max(consumed);
                merge_extremes(&mut dest.highs, src.highs, now, floor, true, covered);
            }
            merge_extremes(&mut dest.lows, src.lows, now, now.saturating_sub(RANGE), false, covered);
        }
    }
}
