//! Per-lot paired spread trailing exits. Only prices are observed here.
//! Funding, fees, order sizing and confirmations remain in the normal exit path.
use super::*;

const TIMEOUT_MS: u64 = 8 * 60 * 60 * 1_000;
const ARM: Decimal = Decimal::from_parts(7, 0, 0, false, 0);
pub(crate) const FLOOR: Decimal = Decimal::from_parts(5, 0, 0, false, 0);
const REBOUND: Decimal = Decimal::ONE;

pub(super) fn unarmed_target(lot: &Lot, now: u64) -> Decimal {
    if now.saturating_sub(lot.opened_ms) >= TIMEOUT_MS { FLOOR } else { ARM }
}

pub(crate) fn rebound_spread(s: &Snapshot, lot: &Lot) -> Option<Decimal> {
    if !s.config.moving_spread { return None; }
    s.trailing_lows.get(&lot.id).map(|low| *low + REBOUND)
}

/// Prefer the largest protected paired slice, then the tightest guard.
/// Track the executable VWAP, rather than using the changing guard allowance
/// as market movement. The 7U and 5U gates both use worst-case limits.
fn observation(s: &Snapshot, books: &[Book; 2], units: i64, now: u64) -> Result<Option<(Decimal, Decimal)>> {
    let mut size = 0;
    let mut bound = Decimal::ZERO;
    for bps in profit_guard_steps(&s.config) {
        let qty = profit_slice_units(s, books, units, now, bps)?;
        if qty <= size { continue; }
        let [l, e] = [Venue::Lighter, Venue::Entropy].map(|v|
            execution::protected_price_bound(s, &books[v.index()], v, s.direction.side(v, Action::Close), bps));
        let limits = [l?, e?];
        bound = limits[s.direction.short()] - limits[s.direction.long()];
        size = qty;
        if size == units { break; }
    }
    if size == 0 { return Ok(None); }
    Ok(Some((bound, s.direction.exit(books, size)?)))
}

/// Once armed, a lot keeps its low across restarts, reductions and the 8h
/// boundary. A lot that has never armed switches to the 5U gate after 8h.
pub(super) fn observe(s: &mut Snapshot, books: &[Book; 2], now: u64) -> Result<()> {
    let mut quotes = std::collections::BTreeMap::new();
    for lot in &s.lots {
        let armed = s.trailing_lows.contains_key(&lot.id);
        if now < lot.opened_ms || (!armed && unarmed_target(lot, now) == FLOOR) { continue; }
        let quote = match quotes.entry(lot.units) {
            std::collections::btree_map::Entry::Occupied(e) => *e.get(),
            std::collections::btree_map::Entry::Vacant(e) => *e.insert(observation(s, books, lot.units, now)?),
        };
        let Some((protected, executable)) = quote else { continue; };
        if !armed && lot.entry_spread - protected < ARM { continue; }
        if s.trailing_lows.get(&lot.id).is_none_or(|low| executable < *low) {
            s.trailing_lows.insert(lot.id.clone(), executable);
            // A pre-dispatch reprice may also invalidate a previous rebound.
            s.previous_group_exit.remove(&lot.id);
        }
    }
    Ok(())
}

pub(super) fn eligible(s: &Snapshot, lot: &Lot, books: &[Book; 2], qty: i64,
    protected: Decimal, now: u64) -> Result<bool> {
    if now < lot.opened_ms || lot.entry_spread - protected < FLOOR { return Ok(false); }
    match rebound_spread(s, lot) {
        Some(trigger) => Ok(s.direction.exit(books, qty)? >= trigger),
        None => Ok(unarmed_target(lot, now) == FLOOR),
    }
}

#[cfg(test)]
#[path = "trailing_exit_tests.rs"]
mod tests;
