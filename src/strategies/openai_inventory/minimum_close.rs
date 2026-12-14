//! A minimum-size refusal is not a price timeout. Check the *same* owned
//! exposure locally before scheduling any network reconciliation.
use super::*;

pub(super) const WAIT: &str = "below Entropy minimum for partial close; waiting for a legal reducing order";

/// Use the wire price, including the venue's rounding direction. Closing a
/// single logical lot is not a full-position reduction on a multi-lot account.
pub(crate) fn legal_reduction(
    s: &Snapshot, venue: Venue, side: Side, qty: i64, limit: Decimal,
) -> Result<bool> {
    let market = s.config.market;
    let position = s.positions[venue.index()].units;
    if qty <= 0 || qty % market.venue_step(venue) != 0 || position.signum() != -side.sign()
        || qty > position.abs() || limit <= Decimal::ZERO {
        return Ok(false);
    }
    let wire = market.protected_price(venue, limit, side == Side::Buy)?;
    Ok(qty == position.abs() || (qty >= market.minimum_units(venue)
        && market.quantity(qty) * wire >= Decimal::from(10)))
}

/// The only legacy exception is a previously attempted close with one
/// confirmed first fill and two terminal, zero-fill Entropy attempts.
/// This is an admission check, never authority to submit an order.
pub(crate) fn minimum_close_resume_eligible(s: &Snapshot) -> bool {
    let Some(p) = &s.pending else {return false};
    let (Some(first),Some(hedge),Some(repair)) = (&p.first,&p.hedge,&p.repair) else {return false};
    if p.minimum_recovery.is_some() || s.schema != 1 || !s.config.auto_neutralize || !s.stop_requested || !s.paused
        || s.status != Status::NeedsAttention || s.reason != RESIDUAL_HALT
        || s.live_orphan.is_some() || s.liquidation_protection.is_some() || s.loss_stop.is_some()
        || emergency_exit::active(s) || s.close_requested || s.stop_after_close
        || p.action != Action::Close || !p.failed || p.first_venue != Venue::Lighter
        || !p.first_terminal || !p.hedge_terminal || !p.repair_terminal
        || p.align_close.is_some() || p.align_close_filled != 0 || p.unwind_hedge.is_some()
        || p.unwind_hedge_filled != 0 || p.entry_hedge_retry.is_some()
        || p.first_filled != p.requested_units || p.first_filled <= 0
        || p.first_filled % s.config.common_step() != 0 || p.hedge_filled != 0 || p.repair_filled != 0
        || p.repair_retry_after_ms.is_none() || !p.recovery_wait_reason.contains("Order must have minimum value")
        || p.id.is_empty() || s.closed_lot_allocations.contains_key(&p.id) {
        return false;
    }
    let suffix = if p.repair_attempt == 0 {"repair".into()} else {format!("repair-{}",p.repair_attempt)};
    for (r,venue,phase) in [(first,Venue::Lighter,"first"),(hedge,Venue::Entropy,"hedge"),
                           (repair,Venue::Entropy,suffix.as_str())] {
        if r.id != format!("{}-v2-{phase}",p.id) || r.venue != venue || !r.reduce_only
            || r.units != p.requested_units || r.limit <= Decimal::ZERO
            || r.side != s.direction.side(venue,Action::Close) {return false;}
    }
    let mut seen = std::collections::BTreeSet::new();
    let allocations = p.close_allocations.iter().try_fold(0_i64, |n,a| {
        if a.units <= 0 || a.units % s.config.common_step() != 0 || !seen.insert(&a.lot_id)
            || !s.lots.iter().any(|l|l.id == a.lot_id && l.units >= a.units)
            || p.close_lot_id.as_ref().is_some_and(|id|id != &a.lot_id) { return None; }
        n.checked_add(a.units)
    });
    if allocations != Some(p.requested_units) { return false; }
    let prefix = format!("{}-v2-",p.id);
    let mut filled = 0_i64;
    let mut value = Decimal::ZERO;
    for f in s.fills.values().filter(|f| f.order_id == p.id || f.order_id.starts_with(&prefix)) {
        if f.order_id != first.id || f.venue != Venue::Lighter || f.side != first.side
            || f.units <= 0 || f.price <= Decimal::ZERO || f.units > first.units-filled { return false; }
        filled += f.units;
        value += f.price * Decimal::from(f.units);
    }
    let held = s.paired_units();
    filled == first.units && value == p.first_value && held > filled
        && s.positions[0].units == s.direction.sign()*(held-filled)
        && s.positions[1].units == -s.direction.sign()*held
        && matches!(legal_reduction(s,Venue::Entropy,repair.side,repair.units,repair.limit), Ok(false))
}

/// Keep a legal remainder when protected depth permits only part of a repair.
/// The only exception is the last reduction of the entire venue position.
pub(super) fn close_slice(s: &Snapshot,side: Side,wanted:i64,available:i64,limit:Decimal)->Result<i64>{
    let venue=Venue::Entropy;
    let legal=|q|legal_reduction(s,venue,side,q,limit);
    ensure!(legal(wanted)?,WAIT);
    if available==wanted {return Ok(wanted);}
    ensure!(legal(available)?,"insufficient depth");
    if wanted==s.positions[venue.index()].units.abs() || legal(wanted-available)? {
        return Ok(available);
    }
    let step=s.config.market.venue_step(venue);
    let (mut lo,mut hi)=(1,wanted/step);
    while lo<hi {
        let mid=lo+(hi-lo)/2;
        if legal(mid*step)? {hi=mid;}else{lo=mid+1;}
    }
    let qty=wanted-lo*step;
    ensure!(qty<=available && legal(qty)?,"insufficient depth");
    Ok(qty)
}

pub(super) fn verified_accounts(s:&Snapshot, accounts:&[AccountEvidence;2], now:u64) -> Result<()> {
    s.assert_reconciled(accounts)?;
    for (i,a) in accounts.iter().enumerate() {
        let bound = if i==0 { &s.config.lighter_account } else { &s.config.entropy_account };
        ensure!(a.authenticated && &a.account == bound && a.open_orders == 0
            && a.observed_ms > 0 && a.observed_ms <= now && now-a.observed_ms <= s.config.account_max_age_ms,
            "minimum close requires fresh, bound accounts without orders");
    }
    Ok(())
}

/// The next ordinary retry may be due even while quotes are missing. A
/// minimum refusal, however, stays dormant until a legal order is possible.
pub(crate) fn repair_ready(s:&Snapshot, books:&[Book;2], now:u64) -> bool {
    if automatic_repair_due(s,now) {return true;}
    let Some(p) = &s.pending else {return false};
    if !s.config.auto_neutralize || s.live_orphan.is_some() || emergency_exit::active(s)
        || s.status != Status::NeedsAttention || p.action != Action::Close || p.first_venue != Venue::Lighter
        || recovery_phase(s) != Some(RecoveryPhase::Repair)
        || !p.repair_retry_after_ms.is_some_and(|at|now>=at)
        || !minimum_order_failure(&p.recovery_wait_reason) || p.unwind_hedge.is_some()
        || books.iter().any(|b|b.validate(now,s.config.book_max_age_ms).is_err()) {return false;}
    if p.recovery_wait_reason != WAIT {
        // Never retry an unexplained venue refusal on an already legal order.
        let Some(r) = &p.repair else {return false};
        if r.venue != Venue::Entropy || !r.reduce_only || r.units <= 0
            || r.side != s.direction.side(Venue::Entropy,Action::Close)
            || !matches!(legal_reduction(s,r.venue,r.side,r.units,r.limit),Ok(false)) {return false;}
    }
    let qty = p.first_filled - p.paired_filled() - p.repair_filled;
    let side = s.direction.side(Venue::Entropy,Action::Close);
    request_with_slippage(s,books,Venue::Entropy,side,qty,true,"repair",now,
        Decimal::from(next_recovery_slippage(p))).is_ok()
}
