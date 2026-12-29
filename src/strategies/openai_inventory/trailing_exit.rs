//! Per-lot trailing exits with a cost-based exemption from the rebound.
//! Confirmations and the strictly positive protected P&L gate are shared.
use super::*;

pub(crate) const FLOOR: Decimal = Decimal::from_parts(5, 0, 0, false, 0);
const REBOUND_RATE: Decimal = Decimal::from_parts(1, 0, 0, false, 1);

pub(super) fn unarmed_target(_lot: &Lot, _now: u64) -> Decimal {
    FLOOR
}

/// Use the whole remaining lot for both the monitor and every slice/guard
/// candidate. The top closing prices estimate fees only. Actual execution
/// still has to pass the full depth and P&L checks at both protected limits.
pub(crate) fn cost_per_unit(s: &Snapshot, lot: &Lot, books: &[Book; 2], remaining_funding: Decimal) -> Option<Decimal> {
    if !s.config.moving_spread || lot.units <= 0 { return None; }
    let mut cost = lot.entry_spread - lot.entry_net_spread?
        - remaining_funding / s.config.quantity(lot.units);
    for (venue, fee) in [(Venue::Lighter, s.config.fee_lighter), (Venue::Entropy, s.config.fee_entropy)] {
        if fee.is_zero() { continue; }
        let book = &books[venue.index()];
        let price = match s.direction.side(venue, Action::Close) {
            Side::Buy => book.asks.first()?.price,
            Side::Sell => book.bids.first()?.price,
        };
        if price <= Decimal::ZERO { return None; }
        cost += price * fee;
    }
    Some(cost)
}

pub(crate) fn rebound_spread(s: &Snapshot, lot: &Lot) -> Option<Decimal> {
    if !s.config.moving_spread { return None; }
    // Derive the trigger from this lot's durable low, including after a
    // partial close or a restart. A rebound never shrinks its own threshold.
    let low = *s.trailing_lows.get(&lot.id)?;
    let contraction = lot.entry_spread - low;
    Some(low + (contraction * REBOUND_RATE).clamp(Decimal::ONE, Decimal::from(3)))
}

/// Prefer the largest protected paired slice, then the tightest guard.
/// Track the executable VWAP, rather than using the changing guard allowance
/// as market movement. Both arming and exit require 5U at the protected limits.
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

/// Holding time never replaces evidence of a pullback from a tracked low.
pub(super) fn observe(s: &mut Snapshot, books: &[Book; 2], now: u64) -> Result<()> {
    let mut quotes = std::collections::BTreeMap::new();
    for lot in &s.lots {
        let armed = s.trailing_lows.contains_key(&lot.id);
        if now < lot.opened_ms { continue; }
        let quote = match quotes.entry(lot.units) {
            std::collections::btree_map::Entry::Occupied(e) => *e.get(),
            std::collections::btree_map::Entry::Vacant(e) => *e.insert(observation(s, books, lot.units, now)?),
        };
        let Some((protected, executable)) = quote else { continue; };
        if !armed && lot.entry_spread - protected < FLOOR { continue; }
        if s.trailing_lows.get(&lot.id).is_none_or(|low| executable < *low) {
            s.trailing_lows.insert(lot.id.clone(), executable);
            // A pre-dispatch reprice may also invalidate a previous rebound.
            s.previous_group_exit.remove(&lot.id);
        }
    }
    Ok(())
}

pub(super) fn eligible(s: &Snapshot, lot: &Lot, books: &[Book; 2], qty: i64,
    protected: Decimal, now: u64, funding: &accounting::ProfitFunding) -> Result<bool> {
    if now < lot.opened_ms || lot.entry_spread - protected < FLOOR { return Ok(false); }
    // Once costs consume the entire floor, do not require a rebound that
    // might turn a small positive exit into a loss. Never bypass the floor.
    if cost_per_unit(s, lot, books, funding.remaining(lot)?).is_some_and(|cost| cost >= FLOOR) {
        return Ok(true);
    }
    match rebound_spread(s, lot) {
        Some(trigger) => Ok(s.direction.exit(books, qty)? >= trigger),
        None => Ok(false),
    }
}

#[cfg(test)]
#[path = "trailing_exit_tests.rs"]
mod tests;
