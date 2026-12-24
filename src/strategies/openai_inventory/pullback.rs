//! An independent entry signal, using the same full-size VWAPs as the 8h range.
use super::*;

pub(crate) const LEVEL: usize = 1003;
pub(crate) const WINDOW_MS: u64 = WINDOW_BARS * BAR;
pub(crate) const STEP: Decimal = Decimal::from_parts(5, 0, 0, false, 0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Peak {
    pub(crate) dir: Direction,
    pub(crate) at: u64,
    pub(crate) spread: Decimal,
}

// Keep only undominated prices. No second-by-second history is written to
// the trading ledger. The existing 5m ranges still serve older snapshots.
#[derive(Clone, Debug, Default)]
pub(super) struct Window {
    since: Option<u64>,
    maxima: VecDeque<(u64, Decimal)>,
}

impl Window {
    // Preserve timestamps through a warm start. A checkpoint may also have
    // a higher 5m maximum that is missing from the public seconds. Only use
    // exact expiry once those unmatched buckets have left the window.
    pub(super) fn merge(&mut self, archived: Self, ledger: &VecDeque<(u64, [Option<Band>; 2])>,
        history: &VecDeque<(u64, [Option<Band>; 2])>, i: usize, now: u64) {
        let mut since = now.saturating_sub(WINDOW_MS);
        for &(bucket, values) in ledger {
            let Some(band) = values[i] else { continue; };
            if self.since.is_some_and(|start| bucket * BAR >= start) { continue; }
            if !history.iter().any(|(b, v)| *b == bucket && v[i].is_some_and(|a| a.high >= band.high)) {
                since = since.max((bucket + 1) * BAR);
            }
        }
        let mut samples = archived.maxima;
        samples.append(&mut self.maxima);
        samples.make_contiguous().sort_unstable();
        self.since = Some(since);
        for (ms, value) in samples { self.record(ms, Some(value)); }
    }

    pub(super) fn record(&mut self, now: u64, value: Option<Decimal>) {
        self.since.get_or_insert(now);
        let cutoff = now.saturating_sub(WINDOW_MS);
        while self.maxima.front().is_some_and(|&(ms, _)| ms <= cutoff) {
            self.maxima.pop_front();
        }
        if let Some(px) = value {
            while self.maxima.back().is_some_and(|&(_, last)| last <= px) {
                self.maxima.pop_back();
            }
            self.maxima.push_back((now, px));
        }
    }
}

pub(crate) fn high(s: &Snapshot, now: u64) -> Option<Decimal> {
    let i = s.direction.long();
    let window = &s.moving.highs[i];
    let cutoff = now.checked_sub(WINDOW_MS)?;
    // Require the same consecutive coverage as the opening range. For
    // preloaded buckets without exact timestamps, retain the whole oldest
    // bucket until it rolls off; never infer a new high from missing data.
    let band = s.moving.range(now, s.direction)?;
    if window.since.is_some_and(|start| start <= cutoff) {
        return window.maxima.iter().find(|(ms, _)| *ms > cutoff).map(|&(_, px)| px);
    }
    let current = s.moving.ranges.back().filter(|r| r.0 == now / BAR)
        .and_then(|r| r.1[i]).map(|b| b.high);
    Some(current.map_or(band.high, |px| px.max(band.high)))
}

pub(crate) fn qualifies(s: &Snapshot, price: Decimal) -> bool {
    s.last_pullback_high.is_none_or(|last| price - last >= STEP)
}

fn tracking(s: &Snapshot) -> bool {
    s.config.market == MarketPair::Openai && s.config.moving_spread
        && s.anchor.is_some() && !s.lots.is_empty() && !s.paused
        && !s.stop_requested && !s.close_requested && s.loss_stop.is_none()
        && (s.status == Status::Running || (s.pending.is_some()
            && matches!(s.status, Status::Recovering | Status::RecoveringExposure)))
}

fn reset_timer(s: &mut Snapshot) {
    for clock in &mut s.entry_confirmations {
        if clock.is_some_and(|(_, level)| level == LEVEL) { *clock = None; }
    }
}

/// Called before inserting the current sample. A historical preload runs on
/// a flat snapshot and can never arm an entry. A new peak starts a new clock.
pub(super) fn observe(s: &mut Snapshot, now: u64, price: Option<Decimal>) {
    if !tracking(s) || !matches!(s.moving.trend(now, s.direction), Some(Trend::Rising | Trend::Sideways)) {
        s.pullback_peak = None;
        reset_timer(s);
        return;
    }
    let Some(price) = price else { reset_timer(s); return; };
    let Some(prior) = high(s, now) else {
        s.pullback_peak = None;
        reset_timer(s);
        return;
    };
    if price > prior && qualifies(s, price) {
        s.pullback_peak = Some(Peak { dir: s.direction, at: now, spread: price });
        reset_timer(s);
    } else if s.pullback_peak.is_some_and(|peak| peak.spread - price < Decimal::ONE) {
        reset_timer(s);
    }
}

pub(super) fn eligible(s: &Snapshot, now: u64, spread: Decimal) -> bool {
    let Some(peak) = s.pullback_peak else { return false; };
    s.status == Status::Running && tracking(s)
        && peak.dir == s.direction && peak.at < now && now - peak.at < WINDOW_MS
        && qualifies(s, peak.spread) && peak.spread - spread >= Decimal::ONE
        && high(s, now).is_some_and(|highest| highest == peak.spread)
}
