//! A per-group stop survives partial exits and restart. An old lot has no
//! membership, even when its level is subsequently reused by a new lot.
use super::*;

pub(crate) const LIMIT: Decimal = Decimal::from_parts(10, 0, 0, false, 0);

pub(super) fn active(s: &Snapshot) -> bool {
    s.config.moving_spread
        && s.lots
            .iter()
            .any(|l| s.group_stops.get(&l.id) == Some(&true))
}

/// Use actual signed cash flows on both venues, including earlier reductions.
/// When the full book is too thin to value a lot, only latch if even filling
/// everything at the best bid/ask without slippage would breach the limit.
pub(super) fn observe(
    s: &mut Snapshot,
    books: &[Book; 2],
    now: u64,
    funding: &accounting::ProfitFunding,
) {
    if !s.config.moving_spread
        || s.group_stops.is_empty()
        || s.pending.is_some()
        || books
            .iter()
            .any(|b| b.validate(now, s.config.book_max_age_ms).is_err())
    {
        return;
    }
    for lot in &s.lots {
        if s.group_stops.get(&lot.id) != Some(&false) || lot.opened_ms > now {
            continue;
        }
        let Some(cash) = funding.stop_cash.get(&lot.id) else {
            continue;
        };
        let exit = accounting::estimate_close_cash(s, lot, books, now).unwrap_or_else(|_| {
            let short = books[s.direction.short()].asks[0].price;
            let long = books[s.direction.long()].bids[0].price;
            s.config.quantity(lot.units) * (long - short)
        });
        if *cash + exit <= -LIMIT {
            s.group_stops.insert(lot.id.clone(), true);
        }
    }
}

/// Only one owner per loss reduction. Never borrow quantity from an older
/// group to meet the venue minimum. A thin book must not block a second stop.
pub(super) fn plan(
    s: &Snapshot,
    books: &[Book; 2],
    now: u64,
) -> Result<Option<(CloseAllocation, Option<u32>)>> {
    if !active(s) || s.close_requested || s.loss_stop.is_some() {
        return Ok(None);
    }
    for lot in &s.lots {
        if s.group_stops.get(&lot.id) != Some(&true) {
            continue;
        }
        let mut best = 0;
        let mut guard = None;
        for step in 1..=if dynamic_profit(s) { PROFIT_MAX_BPS } else { 1 } {
            let bps = if dynamic_profit(s) {
                Decimal::from(step)
            } else {
                s.config.execution_slippage_bps
            };
            let qty = profit_slice_units(s, books, lot.units, now, bps)?;
            if qty <= best || !legal_profit_size(s, books, qty, now, bps)? {
                continue;
            }
            best = qty;
            guard = dynamic_profit(s).then_some(step);
            if best == lot.units {
                break;
            }
        }
        if best > 0 {
            return Ok(Some((
                CloseAllocation {
                    lot_id: lot.id.clone(),
                    units: best,
                },
                guard,
            )));
        }
    }
    Ok(None)
}

pub(super) fn owns(s: &Snapshot, op: &Operation) -> bool {
    s.config.moving_spread
        && op.action == Action::Close
        && op
            .close_lot_id
            .as_ref()
            .is_some_and(|id| s.group_stops.get(id) == Some(&true))
}

/// Dispatch only the frozen allocation. A rejected reservation leaves the
/// durable latch in place for a new evaluation. Submitted orders reconcile
/// through the same parallel, reduce-only protocol as profitable exits.
pub(super) fn dispatchable(
    s: &Snapshot,
    op: &Operation,
    books: &[Book; 2],
    now: u64,
) -> Result<bool> {
    let [a] = op.close_allocations.as_slice() else {
        return Ok(false);
    };
    if !owns(s, op)
        || s.close_requested
        || s.loss_stop.is_some()
        || s.live_orphan.is_some()
        || s.deferred_rules_recovery
        || s.liquidation_protection.is_some()
        || emergency_exit::active(s)
        || op.close_lot_id.as_ref() != Some(&a.lot_id)
        || a.units != op.requested_units
        || op.first.is_some()
        || op.hedge.is_some()
        || op.parallel_close.is_some()
        || op.first_filled != 0
        || op.hedge_filled != 0
    {
        return Ok(false);
    }
    let Some(lot) = s.lots.iter().find(|l| l.id == a.lot_id) else {
        return Ok(false);
    };
    let guard = close_slippage(s, op);
    if a.units <= 0
        || a.units > lot.units
        || lot.level != op.level
        || !legal_profit_size(s, books, a.units, now, guard)?
        || (a.units < lot.units && !legal_profit_size(s, books, lot.units - a.units, now, guard)?)
    {
        return Ok(false);
    }
    for v in [Venue::Lighter, Venue::Entropy] {
        execution::protected_limit_with_slippage(
            s,
            books,
            v,
            s.direction.side(v, Action::Close),
            a.units,
            now,
            guard,
        )?;
    }
    Ok(true)
}

#[cfg(test)]
#[path = "group_stop_tests.rs"]
mod tests;
