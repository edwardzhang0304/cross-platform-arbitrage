//! Durable paired workflow. Every dispatch is persisted before the account worker receives it.
use super::{store::Store, venue::AccountWorker, *};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;

#[path = "parallel_entry.rs"]
pub(crate) mod parallel_entry;
#[path = "parallel_close.rs"]
pub(super) mod parallel_close;
#[path = "entry_hedge_retry.rs"]
pub(super) mod entry_hedge_retry;
#[path = "minimum_close.rs"]
mod minimum_close;
#[path = "minimum_recovery.rs"]
pub(crate) mod minimum_recovery;
pub(crate) use minimum_close::{legal_reduction, minimum_close_resume_eligible, repair_ready};
#[cfg(test)]
#[path = "minimum_recovery_tests.rs"]
mod minimum_recovery_tests;
#[cfg(test)]
pub(crate) use minimum_recovery_tests::minimum_close_fixture;

pub(super) const REPAIR_RETRY_DELAY_MS: u64 = 3_000;
pub const RECOVERY_INITIAL_SLIPPAGE_BPS: u32 = 2;
pub const RECOVERY_MAX_SLIPPAGE_BPS: u32 = 5;
/// Read-only capability used to verify that a user-requested reload took effect.
pub const RESIDUAL_RECOVERY_VERSION: u32 = 8;
pub fn recovery_policy(config: Option<&InventoryConfig>) -> serde_json::Value {
    let legacy = InventoryConfig::default();
    let config = config.unwrap_or(&legacy);
    serde_json::json!({"retry_interval_ms":REPAIR_RETRY_DELAY_MS,
        "initial_slippage_bps":RECOVERY_INITIAL_SLIPPAGE_BPS,
        "step_slippage_bps":1,"max_slippage_bps":RECOVERY_MAX_SLIPPAGE_BPS,
        "unknown_order_action":"lookup_only",
        "openai_entry":{"dispatch":"parallel_ioc","completion_attempts":1,
            "original_window_ms":parallel_entry::ORIGINAL_WINDOW_MS,
            "completion_window_ms":parallel_entry::COMPLETION_WINDOW_MS,
            "total_window_ms":parallel_entry::TOTAL_WINDOW_MS,"completion_slippage_bps":ENTRY_MAX_BPS,
            "spread_concession":"1","spread_floor":"5"},
        "openai_trailing_exit":{"dispatch":"parallel_ioc","repair":"verified_position_gap_only"},
        "close_alignment":"remaining_original_close_budget",
        "minimum_order_failure":"verified_single_topup_then_reduce",
        "lighter_parallel_close":"order_vwap_single_topup_then_reduce",
        "entry_guard_bps":if dynamic_entry(config) { (1..=ENTRY_MAX_BPS).map(Decimal::from).collect::<Vec<_>>() }
            else { vec![config.entry_slippage()] },
        "profit_guard_bps":strategy::profit_guard_steps(config),
        "entry_hedge_retry":{"retry_interval_ms":3000,"initial_slippage_bps":config.entry_slippage(),
            "slippage_bps":(1..=4).map(|attempt|entry_hedge_retry::slippage(config,attempt)).collect::<Vec<_>>(),
            "after_exhaustion":"reduce_unpaired_exposure","unknown_order_action":"lookup_only"}})
}
const RESIDUAL_HALT: &str = "residual could not be neutralized within protected execution; manual attention required";
const ALIGNMENT_HALT: &str = "close precision alignment incomplete; residual review required";
const UNWIND_HALT: &str = "non-common hedge fill could not be fully unwound; reconciliation required";
const MINIMUM_CLOSE_HALT: &str = "remaining reserved close is below venue minimum; manual reconciliation required";

fn minimum_order_failure(reason: &str) -> bool {
    reason.contains("below Lighter minimum") || reason.contains("below Entropy minimum")
        || reason.contains("Order must have minimum value") || reason == MINIMUM_CLOSE_HALT
}

// Finish only the quantity already reserved for this close. Rounding a tiny
// partial fill to the next common step can itself create an illegal dust order.
fn close_alignment_units(s: &Snapshot) -> Result<i64> {
    let p=s.pending.as_ref().context("missing close operation")?;
    ensure!(p.action==Action::Close && p.first_venue==Venue::Lighter
        && p.first_terminal && p.first_filled>0 && p.hedge.is_none()
        && p.hedge_filled==0 && p.repair.is_none() && p.repair_filled==0,
        "close alignment cannot change an existing hedge or repair");
    let remaining=p.requested_units.checked_sub(p.first_filled).context("close alignment quantity overflow")?;
    ensure!(remaining>0 && remaining<=s.positions[0].units.abs(),"close alignment exceeds original quantity");
    Ok(remaining)
}

fn close_alignment_needed(s: &Snapshot, p: &Operation, books: &[Book;2]) -> bool {
    if p.action!=Action::Close {return false;}
    if p.align_close.is_some() && !p.align_close_terminal {return true;}
    if p.first_filled%s.config.common_step()!=0 {return true;}
    // A common-size partial fill can still be too small for the other venue.
    // Do not expand an already submitted hedge, or touch any unreserved group.
    let side=s.direction.side(Venue::Entropy,Action::Close);
    let limit=books[1].mid().and_then(|_|protected_price_bound(s,&books[1],Venue::Entropy,
        side,strategy::close_slippage(s, p)).ok());
    p.first_filled<p.requested_units && p.hedge.is_none() && p.repair.is_none()
        && p.first_filled<s.positions[1].units.abs()
        && limit.is_some_and(|px|matches!(legal_reduction(s,Venue::Entropy,side,p.first_filled,px),Ok(false)))
}

#[derive(Clone, Copy, PartialEq)]
enum RecoveryPhase { Repair, Alignment, Unwind }

fn retry_delay(_: u32) -> u64 { REPAIR_RETRY_DELAY_MS }
fn recovery_slippage(p:&Operation)->u32 {p.recovery_slippage_bps.clamp(RECOVERY_INITIAL_SLIPPAGE_BPS,RECOVERY_MAX_SLIPPAGE_BPS)}
fn next_recovery_slippage(p:&Operation)->u32 {p.recovery_slippage_bps.saturating_add(1).clamp(RECOVERY_INITIAL_SLIPPAGE_BPS,RECOVERY_MAX_SLIPPAGE_BPS)}
fn recovery_request(reduce:bool,suffix:&str)->bool {reduce && matches!(suffix,"repair"|"align-close"|"unwind-hedge")}
fn price_unavailable(e:&anyhow::Error)->bool {matches!(e.to_string().as_str(),
    "depth exceeds protected execution price"|"protected recovery depth below venue quantity step"|"insufficient depth")}

// A terminal failure can be retried; an unknown request must only be looked up.
fn recovery_phase(s: &Snapshot) -> Option<RecoveryPhase> {
    let p = s.pending.as_ref()?;
    if p.parallel_entry.is_some() || p.parallel_close.is_some() || p.minimum_recovery.is_some() || !p.first_terminal { return None; }
    if s.reason == RESIDUAL_HALT && p.hedge_terminal && p.repair_terminal
        && p.align_close.as_ref().is_none_or(|_| p.align_close_terminal)
        && p.unwind_hedge.as_ref().is_none_or(|_| p.unwind_hedge_terminal
            && p.unwind_hedge_filled == p.hedge_filled)
        && p.first_filled > p.paired_filled() + p.repair_filled {
        Some(RecoveryPhase::Repair)
    } else if s.reason == ALIGNMENT_HALT && p.action == Action::Close
        && p.align_close_terminal && p.first_filled < p.requested_units
        && p.hedge.is_none() && p.hedge_filled == 0 && p.repair.is_none() && p.repair_filled == 0 {
        Some(RecoveryPhase::Alignment)
    } else if s.reason == UNWIND_HALT && p.action == Action::Open
        && p.first_venue == Venue::Entropy && p.hedge_terminal
        && p.hedge_filled % s.config.common_step() != 0 && p.unwind_hedge_terminal
        && p.unwind_hedge_filled < p.hedge_filled && p.repair.is_none() && p.repair_filled == 0 {
        Some(RecoveryPhase::Unwind)
    } else { None }
}

#[cfg(test)]
#[path = "repair_tests.rs"]
mod repair_tests;

#[cfg(test)]
#[path = "execution_clock_tests.rs"]
mod clock_tests;

/// Explicit reconciliation may construct a fresh reducing repair only after
/// the prior request is terminal and fresh account evidence matches the owned
/// ledger. A submitted/unknown request is never reset or reissued.
pub fn resume_terminal_repair(
    s: &mut Snapshot,
    accounts: Option<&[AccountEvidence; 2]>,
    now: u64,
) -> Result<bool> {
    let a = accounts.context("fresh account evidence required for repair retry")?;
    s.assert_reconciled(a)?;
    ensure!(
        a.iter().all(|x| {
            x.authenticated
                && x.open_orders == 0
                && x.observed_ms <= now
                && now - x.observed_ms <= s.config.account_max_age_ms
        }),
        "fresh reconciled accounts without orders required for repair retry"
    );
    let Some(p) = s.pending.as_mut() else {
        return Ok(false);
    };
    ensure!(
        p.first_terminal && p.hedge_terminal
            && p.align_close.as_ref().is_none_or(|_| p.align_close_terminal)
            && p.unwind_hedge.as_ref().is_none_or(|_| p.unwind_hedge_terminal),
        "paired legs are not terminal"
    );
    ensure!(p.parallel_entry.is_none() && p.parallel_close.is_none(), "parallel operation owns recovery");
    ensure!(p.minimum_recovery.is_none(), "minimum close owns recovery");
    ensure!(p.repair_terminal, "repair outcome is not terminal");
    let residual = p.first_filled - p.paired_filled() - p.repair_filled;
    ensure!(residual > 0, "no residual exposure requires repair");
    // Count pre-dispatch failures as well as submitted terminal requests.
    p.repair_attempt = p.repair_attempt.checked_add(1).context("repair retry counter overflow")?;
    p.recovery_slippage_bps=next_recovery_slippage(p);
    p.recovery_wait_reason.clear();
    p.repair = None;
    p.repair_terminal = false;
    p.repair_retry_after_ms = None;
    p.quote_wait_started_ms = None;
    Ok(true)
}

pub(super) fn automatic_repair_due(s: &Snapshot, now: u64) -> bool {
    s.config.auto_neutralize && s.live_orphan.is_none()
        && s.status == Status::NeedsAttention && recovery_phase(s).is_some()
        && s.pending.as_ref().is_some_and(|p| p.repair_retry_after_ms.is_some_and(|after| now >= after)
            && (!minimum_order_failure(&p.recovery_wait_reason)
                || (recovery_phase(s)==Some(RecoveryPhase::Alignment)
                    && p.align_close.as_ref().is_some_and(|r|r.units<p.requested_units-p.first_filled))))
}

fn recovery_target(s:&Snapshot,phase:RecoveryPhase)->Result<(Venue,i64,&'static str)> {
    let p=s.pending.as_ref().context("missing recovery operation")?;
    Ok(match phase {
        RecoveryPhase::Repair=>(if p.action==Action::Close {p.hedge_venue()}else{p.first_venue},
            p.first_filled-p.paired_filled()-p.repair_filled,"repair"),
        RecoveryPhase::Alignment=>{
            (Venue::Lighter,close_alignment_units(s)?,"align-close")
        },
        RecoveryPhase::Unwind=>(Venue::Lighter,p.hedge_filled-p.unwind_hedge_filled,"unwind-hedge"),
    })
}

/// Price-only failures advance the durable ladder without sending an order or
/// consuming account-query capacity. Stale/invalid books never advance it.
pub(super) fn defer_unfillable_recovery(s:&mut Snapshot,books:&[Book;2],now:u64)->Result<bool> {
    if !repair_ready(s,books,now) {return Ok(false);}
    let (venue,qty,suffix)=recovery_target(s,recovery_phase(s).unwrap())?;
    let bps=next_recovery_slippage(s.pending.as_ref().unwrap());
    match request_with_slippage(s,books,venue,s.direction.open_side(venue).opposite(),qty,true,suffix,now,Decimal::from(bps)) {
        Ok(_)=>Ok(false),
        Err(e) if e.to_string()==minimum_close::WAIT=>{
            let p=s.pending.as_mut().unwrap();
            p.recovery_wait_reason=minimum_close::WAIT.into();
            p.repair_retry_after_ms=Some(now.saturating_add(REPAIR_RETRY_DELAY_MS));
            Ok(true)
        },
        Err(e) if e.to_string()==MINIMUM_CLOSE_HALT=>{
            s.reason=MINIMUM_CLOSE_HALT.into();
            let p=s.pending.as_mut().unwrap();
            p.recovery_wait_reason=MINIMUM_CLOSE_HALT.into();
            p.repair_retry_after_ms=None;
            Ok(true)
        },
        Err(e) if price_unavailable(&e)=>{
            let p=s.pending.as_mut().unwrap();
            p.repair_attempt=p.repair_attempt.checked_add(1).context("recovery retry counter overflow")?;
            p.recovery_slippage_bps=bps;p.recovery_wait_reason=e.to_string();
            p.repair_retry_after_ms=Some(now.saturating_add(REPAIR_RETRY_DELAY_MS));
            Ok(true)
        },
        Err(e)=>Err(e),
    }
}

/// Caller must obtain explicit REST reconciliation first. Only the confirmed
/// excess from this operation may be reduced. An opening repair unwinds its
/// first leg; a closing repair completes its other leg. Existing pairs remain
/// separately owned. Pause/stop suppress new entries, not protective completion.
pub(super) fn resume_protected_repair(
    s: &mut Snapshot, accounts: &[AccountEvidence; 2], books: &[Book; 2], now: u64,
) -> Result<bool> {
    if !repair_ready(s, books, now) { return Ok(false); }
    if s.deferred_rules_recovery || s.pending.as_ref().is_some_and(|p|minimum_order_failure(&p.recovery_wait_reason) && p.action==Action::Close && p.repair_terminal) {
        minimum_close::verified_accounts(s, accounts, now)?;
    }
    let phase = recovery_phase(s).unwrap();
    if accounts.iter().any(|a| !a.authenticated || a.open_orders != 0
        || a.observed_ms > now || now - a.observed_ms > s.config.account_max_age_ms) {
        return Ok(false);
    }
    s.assert_reconciled(accounts)?;
    let p = s.pending.as_ref().unwrap();
    ensure!(p.first_filled > 0 && p.first_filled <= p.requested_units && p.repair_filled >= 0
        && p.paired_filled() >= 0 && p.paired_filled() + p.repair_filled <= p.first_filled,
        "invalid residual accounting");
    let close = p.action == Action::Close;
    if close {
        ensure!(p.first_venue == Venue::Lighter
            && (phase == RecoveryPhase::Alignment || p.first_filled % s.config.common_step() == 0)
            && p.unwind_hedge.is_none(), "close residual precision or leg ordering is unresolved");
        let planned = if p.close_allocations.is_empty() {
            s.lots.iter().filter(|l| p.close_lot_id.as_ref().is_none_or(|id| id == &l.id))
                .map(|l| CloseAllocation { lot_id: l.id.clone(), units: l.units }).collect::<Vec<_>>()
        } else { p.close_allocations.clone() };
        let mut ids = std::collections::BTreeSet::new();
        ensure!(planned.iter().all(|a| a.units > 0 && a.units % s.config.common_step() == 0
            && ids.insert(&a.lot_id)
            && s.lots.iter().any(|l| l.id == a.lot_id && l.units >= a.units)),
            "close residual allocation is not owned inventory");
        let reserved: i64 = planned.iter().map(|a| a.units).sum();
        ensure!(p.first_filled <= reserved && p.requested_units <= reserved
            && (p.close_allocations.is_empty() || reserved == p.requested_units),
            "close residual exceeds reserved inventory");
    } else {
        ensure!(p.align_close.is_none(), "opening operation contains a close alignment");
    }
    for venue in [Venue::Lighter, Venue::Entropy] {
        let held = if close {
            s.paired_units() - if venue == p.first_venue { p.first_filled }
                else { p.paired_filled() + p.repair_filled }
        } else {
            s.paired_units() + if venue == p.first_venue { p.first_filled - p.repair_filled }
                else { p.paired_filled() }
        };
        ensure!(held >= 0, "repair would exceed owned position");
        let expected = s.direction.open_side(venue).sign() * held;
        ensure!(s.positions[venue.index()].units == expected,
            "residual ownership differs from existing paired inventory");
    }
    if defer_unfillable_recovery(s,books,now)? {return Ok(true);}
    if phase == RecoveryPhase::Repair {
        resume_terminal_repair(s, Some(accounts), now)?;
    } else {
        let p = s.pending.as_mut().unwrap();
        p.repair_attempt = p.repair_attempt.checked_add(1).context("recovery retry counter overflow")?;
        p.recovery_slippage_bps=next_recovery_slippage(p);
        p.recovery_wait_reason.clear();
        p.repair_retry_after_ms = None;
        p.quote_wait_started_ms = None;
        if phase == RecoveryPhase::Alignment { p.align_close = None; p.align_close_terminal = false; }
        else { p.unwind_hedge = None; p.unwind_hedge_terminal = false; }
    }
    s.status = Status::Recovering;
    s.reason = "terminal residual verified; retrying protected reduce-only repair".into();
    Ok(true)
}

/// Same depth/price check at signal reservation and actual dispatch; dispatch always rechecks.
pub(super) fn protected_limit(
    s: &Snapshot,
    books: &[Book; 2],
    venue: Venue,
    side: Side,
    qty: i64,
    now: u64,
) -> Result<Decimal> {
    protected_limit_with_slippage(s,books,venue,side,qty,now,s.config.execution_slippage_bps)
}

pub(super) fn protected_entry_limit(s:&Snapshot,books:&[Book;2],venue:Venue,side:Side,qty:i64,now:u64)->Result<Decimal> {
    protected_limit_with_slippage(s,books,venue,side,qty,now,s.config.entry_slippage())
}

pub(super) const ENTRY_MAX_BPS: u32 = 5;

pub(super) fn dynamic_entry(config: &InventoryConfig) -> bool {
    config.market == MarketPair::Openai && config.entry_slippage_bps == Some(Decimal::from(4))
        && config.accumulation.is_some() && config.entry_confirmation_ms.is_some()
}

#[derive(Clone, Copy, Debug)]
pub(super) struct EntryQuote {
    pub tier: Option<u32>,
    pub spread: Decimal,
}

/// One immutable book pair and one walk of each side for the exact same size.
/// Find the smallest common guard locally. No probes are sent to either venue.
pub(super) fn entry_quote(
    s: &Snapshot, books: &[Book; 2], direction: Direction, qty: i64, now: u64, allow_dynamic: bool,
) -> Result<EntryQuote> {
    if !allow_dynamic || !dynamic_entry(&s.config) {
        let [l, e] = [Venue::Lighter, Venue::Entropy].map(|v|
            protected_entry_limit(s, books, v, direction.open_side(v), qty, now));
        return Ok(EntryQuote { tier: None, spread: (e? - l?) * Decimal::from(direction.sign()) });
    }
    for book in books { book.validate(now, s.config.book_max_age_ms)?; }
    let buy = &books[direction.long()];
    let sell = &books[direction.short()];
    let (_, worst_buy) = buy.vwap(Side::Buy, qty)?;
    let (_, worst_sell) = sell.vwap(Side::Sell, qty)?;
    for tier in 1..=ENTRY_MAX_BPS {
        let [l, e] = [Venue::Lighter, Venue::Entropy].map(|v|
            protected_price_bound(s, &books[v.index()], v, direction.open_side(v), Decimal::from(tier)));
        let limits = [l?, e?];
        let ceiling = limits[direction.long()];
        let floor = limits[direction.short()];
        if worst_buy <= ceiling && worst_sell >= floor {
            return Ok(EntryQuote { tier: Some(tier), spread: floor - ceiling });
        }
    }
    anyhow::bail!("depth exceeds protected execution price")
}

fn reserved_entry_slippage(s: &Snapshot, p: &Operation) -> Decimal {
    if p.action == Action::Open && dynamic_entry(&s.config) {
        if let Some(tier @ 1..=ENTRY_MAX_BPS) = p.entry_slippage_bps { return Decimal::from(tier); }
    }
    s.config.entry_slippage()
}

pub(super) fn protected_limit_with_slippage(s:&Snapshot,books:&[Book;2],venue:Venue,side:Side,qty:i64,now:u64,slippage:Decimal)->Result<Decimal> {
    let b = &books[venue.index()];
    b.validate(now, s.config.book_max_age_ms)?;
    let (_, worst) = b.vwap(side, qty)?;
    let limit = protected_price_bound(s, b, venue, side,slippage)?;
    ensure!(
        if side == Side::Buy { worst <= limit } else { worst >= limit },
        "depth exceeds protected execution price"
    );
    Ok(limit)
}

pub(super) fn protected_price_bound(s:&Snapshot,b:&Book,venue:Venue,side:Side,slippage:Decimal)->Result<Decimal> {
    let best = if side == Side::Buy {
        b.asks[0].price
    } else {
        b.bids[0].price
    };
    let limit = best
        * (Decimal::ONE
            + Decimal::from(side.sign()) * slippage / Decimal::from(10_000));
    let limit=if s.config.market==MarketPair::Anth {
        s.config.market.protected_price(venue,limit,side==Side::Buy)?
    }else{limit};
    Ok(limit)
}

/// A new reducing proposal can be smaller than the configured slice when both
/// venues can execute that same base quantity inside the ordinary price guard.
/// Existing requests, uncertain fills, and entry quantities are never resized.
pub(super) fn protected_close_units(s:&Snapshot,books:&[Book;2],wanted:i64,now:u64)->Result<i64> {
    protected_close_units_at(s, books, wanted, now, s.config.execution_slippage_bps)
}

pub(super) fn protected_close_units_at(s:&Snapshot,books:&[Book;2],wanted:i64,now:u64,slippage:Decimal)->Result<i64> {
    ensure!(wanted>0,"nonpositive close size");
    let mut paired = wanted;
    for venue in [Venue::Lighter,Venue::Entropy] {
        let book=&books[venue.index()];
        book.validate(now,s.config.book_max_age_ms)?;
        let side=s.direction.side(venue,Action::Close);
        let limit=protected_price_bound(s,book,venue,side,slippage)?;
        let mut available=0;
        for level in if side==Side::Buy {&book.asks}else{&book.bids} {
            if if side==Side::Buy {level.price>limit}else{level.price<limit} {break;}
            available+=level.units.min(wanted-available);
            if available==wanted {break;}
        }
        paired=paired.min(available);
    }
    let units=paired/s.config.common_step()*s.config.common_step();
    // Lighter's dust exception is only for closing its whole actual position.
    // A smaller clipped proposal must still be a legal partial reduction.
    if units>0 && units<wanted && units<s.positions[0].units.abs()
        && (units<s.config.market.minimum_units(Venue::Lighter)
            || books[0].vwap(s.direction.side(Venue::Lighter,Action::Close),units)
                .is_ok_and(|(px,_)|s.config.quantity(units)*px<Decimal::from(10))) {
        return Ok(0);
    }
    Ok(units)
}

/// A reducing Entropy repair may consume only the available protected depth.
/// It never exceeds this attempt's limit, rounds up, changes an existing request, or
/// marks the remaining operation complete. The next slice needs a new terminal
/// reconciliation and its own persisted request identity.
fn protected_repair_units(s:&Snapshot,b:&Book,venue:Venue,side:Side,wanted:i64,slippage:Decimal)->Result<i64> {
    let limit=protected_price_bound(s,b,venue,side,slippage)?;
    let mut available=0;
    for level in if side==Side::Buy {&b.asks}else{&b.bids} {
        if if side==Side::Buy {level.price>limit}else{level.price<limit} {break;}
        available+=level.units.min(wanted-available);
        if available==wanted {break;}
    }
    let step=s.config.market.venue_step(venue);
    let units=available/step*step;
    ensure!(units>0,"protected recovery depth below venue quantity step");
    Ok(units)
}

fn request(
    s: &Snapshot,
    books: &[Book; 2],
    venue: Venue,
    side: Side,
    qty: i64,
    reduce: bool,
    suffix: &str,
    now: u64,
) -> Result<OrderRequest> {
    let slippage=if recovery_request(reduce,suffix) {
        Decimal::from(recovery_slippage(s.pending.as_ref().context("missing operation")?))
    }else if !reduce {
        let op = s.pending.as_ref().context("missing entry operation")?;
        op.entry_hedge_retry.as_ref()
            .filter(|r| suffix == "hedge" && r.attempt > 0)
            .map_or_else(|| reserved_entry_slippage(s, op), |r| entry_hedge_retry::slippage(&s.config,r.attempt))
    }else{
        strategy::close_slippage(s, s.pending.as_ref().context("missing close operation")?)
    };
    request_with_slippage(s,books,venue,side,qty,reduce,suffix,now,slippage)
}

fn request_with_slippage(s:&Snapshot,books:&[Book;2],venue:Venue,side:Side,qty:i64,reduce:bool,suffix:&str,now:u64,slippage:Decimal)->Result<OrderRequest> {
    let b = &books[venue.index()];
    b.validate(now, s.config.book_max_age_ms)?;
    ensure!(
        qty > 0 && (venue == Venue::Lighter || qty % s.config.common_step() == 0),
        "unrepresentable hedge quantity"
    );
    // Entropy repair may use a smaller slice. Parallel Lighter reductions
    // are sized separately against the confirmed imbalance.
    let available=if reduce && suffix=="repair" && venue==Venue::Entropy {
        protected_repair_units(s,b,venue,side,qty,slippage)?
    }else{qty};
    let qty=if reduce && venue==Venue::Entropy && matches!(suffix,"hedge"|"repair")
        && s.pending.as_ref().is_some_and(|p|p.action==Action::Close) {
        minimum_close::close_slice(s,side,qty,available,protected_price_bound(s,b,venue,side,slippage)?)?
    }else{available};
    let (vwap, worst) = b.vwap(side, qty)?;
    if !reduce {
        ensure!(
            s.config.quantity(qty) * vwap >= Decimal::from(10),
            "hedge below minimum notional"
        );
    }
    let mut limit = protected_limit_with_slippage(s, books, venue, side, qty, now,slippage)?;
    if reduce && suffix=="align-close" && qty<s.positions[venue.index()].units.abs() {
        let submitted_limit=s.config.market.protected_price(venue,limit,side==Side::Buy)?;
        ensure!(qty>=s.config.market.minimum_units(venue)
            && s.config.quantity(qty)*submitted_limit>=Decimal::from(10),MINIMUM_CLOSE_HALT);
    }
    let op = s
        .pending
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing operation"))?;
    if suffix=="hedge" {
        ensure!(op.entry_hedge_retry.as_ref().is_none_or(|r|r.attempt<=4),
            "entry hedge retry exceeds bounded ladder");
    }
    if suffix == "hedge" && op.action == Action::Open && op.first_venue == Venue::Entropy {
        if let Some(min_spread) = op.min_entry_spread {
            ensure!(
                op.first_filled > 0,
                "missing first-leg fill for hedge budget"
            );
            let first_price = op.first_value / Decimal::from(op.first_filled);
            limit = if side == Side::Buy { limit.min(first_price - min_spread) }
                else { limit.max(first_price + min_spread) };
            ensure!(
                limit > Decimal::ZERO && if side == Side::Buy { worst <= limit } else { worst >= limit },
                "hedge would breach paired entry spread budget"
            );
        }
    }
    let suffix = if suffix=="hedge" && op.entry_hedge_retry.as_ref().is_some_and(|r|r.attempt>0) {
        format!("hedge-retry-{}",op.entry_hedge_retry.as_ref().unwrap().attempt)
    } else if matches!(suffix, "repair" | "align-close" | "unwind-hedge") && op.repair_attempt > 0 {
        format!("{suffix}-{}", op.repair_attempt)
    } else {
        suffix.to_string()
    };
    Ok(OrderRequest {
        id: format!("{}-v2-{suffix}", op.id),
        venue,
        side,
        units: qty,
        limit,
        arrival_mid: b.mid(),
        reduce_only: reduce,
        created_ms: now,
        expires_ms: now + s.config.operation_timeout_ms,
        signed_expires_ms: (venue == Venue::Lighter).then_some(now + 599_000),
    })
}

fn apply(s: &mut Snapshot, which: usize, req: &OrderRequest, result: OrderResult) -> Result<()> {
    let created = result.exchange_created_ms
        .map(|at| req.verified_exchange_created(at)).transpose()?.unwrap_or(req.created_ms);
    for f in result.fills {
        ensure!(
            f.order_id == req.id && f.venue == req.venue && f.side == req.side,
            "fill is not owned by request"
        );
        ensure!(
            f.time_ms >= created.saturating_sub(1000),
            "fill predates order"
        );
        ensure!(f.time_ms <= req.signed_expiry().saturating_add(300_000),
            "fill exceeds bounded order lifetime");
        let was_new = s.record_fill(&f, req.arrival_mid)?;
        if was_new {
            let op = s.pending.as_mut().unwrap();
            match which {
                0 | 5 => {
                    op.first_filled += f.units;
                    op.first_value += f.price * Decimal::from(f.units);
                }
                1 | 6 => {
                    op.hedge_filled += f.units;
                    op.hedge_value += f.price * Decimal::from(f.units);
                }
                2 => op.repair_filled += f.units,
                4 => {
                    op.align_close_filled += f.units;
                    op.first_filled += f.units;
                    op.first_value += f.price * Decimal::from(f.units);
                }
                _ => op.unwind_hedge_filled += f.units,
            }
        }
    }
    // Repair totals span multiple requests. Overfill must be checked against
    // this request's fills, not the cumulative quantity of earlier attempts.
    let request_filled: i64 = s.fills.values().filter(|f| f.order_id == req.id).map(|f| f.units).sum();
    ensure!(request_filled <= req.units, "venue overfill or inconsistent duplicate history");
    let op = s.pending.as_mut().unwrap();
    let qty = match which {
        0 => op.first_filled,
        1 => request_filled,
        2 => request_filled,
        4 => request_filled,
        _ => request_filled,
    };
    ensure!(
        qty <= req.units,
        "venue overfill or inconsistent duplicate history"
    );
    if op.parallel_entry.is_some() {
        ensure!(op.action == Action::Open && op.first_filled <= op.requested_units
            && op.hedge_filled <= op.requested_units && op.repair_filled <= op.first_filled
            && op.unwind_hedge_filled <= op.hedge_filled, "parallel entry exceeds owned quantity");
    } else if op.parallel_close.is_some() {
        // Either primary IOC may fill first. A repair may only shrink the gap.
        ensure!(op.action == Action::Close && req.reduce_only
            && op.first_filled <= op.requested_units
            && op.hedge_filled + op.repair_filled <= op.requested_units
            && (which != 2 || op.hedge_filled + op.repair_filled <= op.first_filled)
            && (which != 4 || op.first_filled <= op.hedge_filled + op.repair_filled),
            "parallel close exceeds owned quantity");
    } else {
        ensure!(op.repair_filled <= op.first_filled - op.paired_filled(),
            "repair exceeds remaining owned exposure");
        ensure!(op.first_filled <= op.requested_units && op.hedge_filled <= op.first_filled
            && op.unwind_hedge_filled <= op.hedge_filled,
            "recovery exceeds original operation quantity");
    }
    match which {
        0 => op.first_terminal = result.terminal,
        1 => op.hedge_terminal = result.terminal,
        2 => op.repair_terminal = result.terminal,
        4 => op.align_close_terminal = result.terminal,
        5 | 6 => op.parallel_entry.as_mut().context("missing parallel entry")?.completion_terminal = result.terminal,
        _ => op.unwind_hedge_terminal = result.terminal,
    };
    if result.terminal && request_filled==0 && req.reduce_only && minimum_order_failure(&result.reason) {
        op.recovery_wait_reason=result.reason.clone();
    }
    if result.terminal && !req.reduce_only && s.pending.as_ref().is_some_and(|p|p.action==Action::Open) {
        if let Some(rejection)=result.rejection {
            entry_margin::record_rejection(s,req,rejection,req.created_ms,&result.reason);
        }
    }
    s.reason = result.reason.clone();
    if result.terminal && s.status == Status::RecoveringExposure {
        s.status = Status::Recovering;
    }
    if !result.terminal {
        s.status = Status::RecoveringExposure;
        s.reason = result.reason;
    }
    Ok(())
}

/// Only a reservation with no attempt marker and no fills is safe to discard.
/// Pause/stop must retain submitted or unknown orders so they can be reconciled.
pub(super) fn reserved_entry(s: &Snapshot) -> bool {
    s.pending.as_ref().is_some_and(|p| p.action == Action::Open && p.parallel_entry.is_none()
        && [&p.first, &p.hedge, &p.repair, &p.align_close, &p.unwind_hedge].iter().all(|r| r.is_none())
        && !p.first_terminal
        && [p.first_filled,p.hedge_filled,p.repair_filled,p.align_close_filled,p.unwind_hedge_filled].iter().all(|n| *n == 0))
}

pub fn cancel_unsent_entry(s: &mut Snapshot) -> bool {
    if !reserved_entry(s) { return false; }
    if let Some(op) = s.pending.as_ref().filter(|p| p.level == manual_entry::LEVEL) {
        s.manual.rejected(&op.id, crate::domain::now_ms(), "未下单，交易已暂停或处于风控保护中");
    }
    s.pending = None;
    strategy::clear_entry_confirmation(s);
    s.reason = "unsent entry cancelled by risk control".into();
    s.status = if s.close_requested && s.paired_units() > 0 { Status::Closing }
        else if s.stop_requested { Status::Stopped } else { Status::PausedEntries };
    true
}

/// Cancel future user-requested exits, not an already submitted/unknown leg.
/// This is deliberately not a venue order cancellation or a risk-lock reset.
pub fn cancel_close_all(s:&mut Snapshot)->Result<()> {
    ensure!(s.loss_stop.is_none() && s.live_orphan.is_none(),
        "risk protection is active; cannot cancel protective liquidation");
    let unsent_close=s.pending.as_ref().is_some_and(|p|p.action==Action::Close
        && [&p.first,&p.hedge,&p.repair,&p.align_close,&p.unwind_hedge].iter().all(|r|r.is_none())
        && [p.first_filled,p.hedge_filled,p.repair_filled,p.align_close_filled,p.unwind_hedge_filled].iter().all(|n|*n==0));
    s.paused=true;s.stop_requested=true;s.resume_after_recovery=false;
    s.close_requested=false;s.stop_after_close=false;s.exit_batch_active=false;
    s.recovery_after_ms=None;
    if unsent_close {s.pending=None;}
    cancel_unsent_entry(s);
    strategy::clear_entry_confirmation(s);
    // Preserve the actionable reason: terminal residual recovery uses it to
    // select the correct reducing phase. A cancel must not strand that phase.
    if s.pending.is_none() && !matches!(s.status,Status::NeedsAttention|Status::Recovering|Status::RecoveringExposure) {
        s.status=Status::Stopped;
        s.reason="unstarted close-all cancelled; trading stopped".into();
    }
    Ok(())
}

pub(super) fn defer_reserved_entry(s: &mut Snapshot, store: &mut Store, now: u64,
    reason: String) -> Result<()> {
    ensure!(reserved_entry(s), "cannot discard an attempted order");
    let mut next = s.clone();
    if let Some(op) = next.pending.as_ref().filter(|p| p.level == manual_entry::LEVEL) {
        next.manual.rejected(&op.id, now, "未下单，发单前账户或保证金核对未通过");
    }
    next.pending = None;
    next.reason = format!("开仓前复查暂缓：{reason}");
    let note = next.reason.clone();
    entry_margin::wait(&mut next, now, note);
    store.commit(&next, now, "entry_preflight_deferred")?;
    *s = next;
    Ok(())
}

/// Each attempt uses a durable order id. An unknown submission is lookup-only.
pub async fn advance(
    s: &mut Snapshot,
    store: &mut Store,
    workers: &[AccountWorker; 2],
    books: &[Book; 2],
    now: u64,
) -> Result<()> {
    if reserved_entry(s) && !(s.paused || s.stop_requested || s.close_requested || s.loss_stop.is_some()) {
        // Replay callers use their supplied clock. The service also reloads
        // both shared books after the account reads.
        let (l,e) = tokio::join!(workers[0].reconcile_account(),workers[1].reconcile_account());
        let checked = workers[0].now_ms().max(now);
        let accounts = match l.and_then(|l| e.map(|e| [l,e])) {
            Ok(accounts) => accounts,
            Err(error) => return defer_reserved_entry(s,store,checked,error.to_string()),
        };
        return advance_with_hedge_evidence(s,store,workers,books,checked,Some(&accounts)).await;
    }
    advance_with_hedge_evidence(s,store,workers,books,now,None).await
}

/// Fresh retry evidence is supplied by the same actor immediately before dispatch.
pub(super) async fn advance_with_hedge_evidence(
    s:&mut Snapshot, store:&mut Store, workers:&[AccountWorker;2], books:&[Book;2],
    now:u64, accounts:Option<&[AccountEvidence;2]>,
) -> Result<()> {
    ensure!(!minimum_recovery::active(s), "minimum close owns recovery");
    if (s.paused || s.stop_requested || s.close_requested || s.loss_stop.is_some() || s.automatic_entry_pause.is_some())
        && cancel_unsent_entry(s) {
        store.commit(s, now, "unsent_entry_cancelled")?;
        return Ok(());
    }
    let unsent_entry = reserved_entry(s);
    if unsent_entry && s.config.moving_spread {
        // Refresh the observation after an account check using the same fresh
        // books that will be validated below, before rechecking the range and direction.
        strategy::observe_entry_mean(s, books, now);
    }
    // No attempt marker means no request could have been sent. A transient
    // stale quote must discard this intention, not strand a flat live worker.
    // Never apply this to a submitted/unknown order or to a protective close.
    let entry_ready = || -> Result<(Option<u32>, Decimal)> {
        for b in books {
            b.validate(now, s.config.book_max_age_ms)?;
        }
        // Revalue all holdings, then require executable depth only for this order.
        s.risk_valuation(books, now)?;
        // The loss latch below must run even when the new valuation breaches it.
        let op = s.pending.as_ref().unwrap();
        if op.level == moving::pullback::LEVEL {
            ensure!(op.pullback_peak.is_some() && op.pullback_peak == s.pullback_peak,
                "pullback peak changed before dispatch");
        }
        if s.is_grid_reuse(op.level) {
            ensure!(s.confirmed_grid_reuse.as_ref() == Some(&op.id),
                "reused grid entry requires fresh confirmation after restart");
        }
        if !s.config.moving_spread && op.level >= s.config.max_groups && s.remaining_time_floor().is_some() {
            ensure!(s.time_add_ready(now), "time addition is no longer eligible");
        }
        ensure!(
            now.saturating_sub(op.created_ms) <= s.config.operation_timeout_ms,
            "entry intention expired"
        );
        let manual = op.level == manual_entry::LEVEL;
        ensure!(manual || strategy::entry_sampling_progress(s, now).ready, "entry history no longer ready");
        let mut threshold = if manual {
            manual_entry::revalidate(s, op, books, now)?
        } else if s.config.moving_spread {
            ensure!(op.entry_slippage_bps.is_some(), "missing protected entry tier");
            moving::required(s,s.direction,now,op.level).context("expired entry reference")?
        } else {
            let mean = strategy::entry_reference_mean_for(s, now, s.direction)
                .ok_or_else(|| anyhow::anyhow!("missing reference mean"))?;
            s.required_entry_spread(mean,op.level)
        };
        if op.entry_slippage_bps.is_some() {
            ensure!(strategy::funding_is_current(s, now), "funding reconciliation required before entry");
            // Never give up the confirmed spread while refreshing a reservation.
            threshold = threshold.max(op.min_entry_spread.context("missing reserved entry floor")?);
        }
        let entry = s.direction.entry(books, op.requested_units)?;
        ensure!(entry >= threshold, "entry spread moved below threshold");
        let quote = entry_quote(s, books, s.direction, op.requested_units, now, op.entry_slippage_bps.is_some())?;
        ensure!(quote.spread >= threshold,
            "paired protected limits no longer meet entry threshold");
        if manual {
            ensure!(quote.tier.is_some_and(|t| Some(t) <= op.entry_slippage_bps), "manual slippage changed");
        } else if s.config.moving_spread {
            ensure!(moving::candidate(s,now,s.direction,entry,quote.spread)==Some(op.level),
                "direction, inventory or range changed before dispatch");
        }
        Ok((quote.tier, threshold))
    };
    let refreshed = (unsent_entry && s.loss_stop.is_none()).then(entry_ready);
    if let Some(Err(error)) = &refreshed {
        if let Some(op) = s.pending.as_ref().filter(|p| p.level == manual_entry::LEVEL) {
            let why = match error.to_string().as_str() {
                "entry spread moved below threshold" | "paired protected limits no longer meet entry threshold"
                    => "未下单，价差已跌破预览底线",
                "entry intention expired" | "手动指令已失效" => "未下单，预览或确认已过期",
                "每边数量已变，请重新预览" => "未下单，数量变化超出预览范围",
                "manual slippage changed" | "depth exceeds protected execution price" | "insufficient depth"
                    => "未下单，预览滑点内深度不足",
                "book disconnected or stale" | "empty book" | "crossed book" => "未下单，发单前报价失效",
                "资金费记录待核对" => "未下单，资金费记录待核对",
                _ => "未下单，发单前交易条件已变化",
            };
            s.manual.rejected(&op.id, now, why);
        }
        s.pending = None;
        s.previous_signal = None;
        s.previous_reverse_signal = None;
        s.status = if s.stop_requested {
            Status::Stopped
        } else if s.paused {
            Status::PausedEntries
        } else {
            Status::Running
        };
        s.reason = "unsent entry expired; waiting for two fresh signals".into();
        store.commit(s, now, "unsent_entry_discarded")?;
        return Ok(());
    }
    let loss_check = super::strategy::enforce_loss_limit(s, books, now);
    // New risk needs a current combined-PnL valuation. Reconciliation of an
    // already-submitted leg must remain possible when market data is absent.
    let changed = if unsent_entry {
        loss_check?
    } else {
        loss_check.unwrap_or(false)
    };
    if changed {
        store.commit(s, now, "loss_limit_latched")?;
    }
    if unsent_entry && s.pending.is_some() && s.loss_stop.is_none() {
        let a = accounts.context("missing paired pre-dispatch accounts")?;
        let op = s.pending.as_ref().unwrap();
        // A mismatch or an outstanding order needs reconciliation. Never
        // turn either into an ordinary retry of a new entry.
        let ownership = s.assert_reconciled(a).and_then(|_| {
            ensure!(s.positions[s.direction.long()].units == s.paired_units()
                && s.positions[s.direction.short()].units == -s.paired_units(), "unpaired inventory");
            ensure!(a.iter().all(|a| a.open_orders == 0), "unresolved venue orders before entry");
            Ok(())
        });
        if let Err(error) = ownership {
            let mut next = s.clone();
            if op.level == manual_entry::LEVEL {
                next.manual.rejected(&op.id, now, "未下单，双边持仓或挂单待核对");
            }
            next.pending = None;
            next.status = Status::NeedsAttention;
            next.reason = error.to_string();
            strategy::clear_entry_confirmation(&mut next);
            store.commit(&next,now,"entry_ownership_halt")?;
            *s = next;
            return Ok(());
        }
        let (tier, floor) = refreshed.context("entry preflight missing")??;
        if let Err(error) = strategy::risk_check_at(s, books, a, now, op.requested_units, Action::Open, tier) {
            return defer_reserved_entry(s,store,now,error.to_string());
        }
        if tier.is_some() {
            // The first attempt marker persists both values before dispatch.
            let op = s.pending.as_mut().unwrap();
            op.entry_slippage_bps = tier;
            op.min_entry_spread = Some(floor);
        }
        if s.config.market.is_openai() && s.config.moving_spread {
            return parallel_entry::start(s, store, workers, books, now, a[0].observed_ms).await;
        }
    }
    if parallel_entry::active(s) {
        return parallel_entry::advance(s, store, workers, books, now, None).await;
    }
    if parallel_close::active(s) {
        return parallel_close::advance(s, store, workers, books, now, None).await;
    }
    if s.pending
        .as_ref()
        .is_some_and(|p| p.action == Action::Close && p.first.is_none())
        && !s.close_requested
        && s.loss_stop.is_none()
    {
        let mut repriced = false;
        let profitable = (|| -> Result<bool> {
            for b in books {
                b.validate(now, s.config.book_max_age_ms)?;
            }
            repriced = strategy::refresh_unsent_close_batch(s, books, now)?;
            strategy::normal_exit_eligible(s, books, now)
        })()
        .unwrap_or(false);
        if repriced { store.commit(s, now, "unsent_profit_batch_repriced")?; }
        if !profitable {
            s.pending = None;
            s.previous_exit = None;
            s.reason = "unsent profit exit no longer eligible; waiting".into();
            store.commit(s, now, "unsent_profit_exit_discarded")?;
            return Ok(());
        }
        if s.config.moving_spread && s.config.market == MarketPair::Openai
            && !emergency_exit::active(s) && s.liquidation_protection.is_none()
            && !s.deferred_rules_recovery {
            return parallel_close::start(s, store, workers, books, now).await;
        }
    }
    if (s.entry_margin_block.is_some() || s.entry_funding_wait.is_some()) && s.pending.as_ref().is_some_and(|p|
        p.action==Action::Open && p.first_terminal && p.hedge.is_none() && !p.hedge_terminal) {
        let mut next=s.clone();let p=next.pending.as_mut().unwrap();
        p.hedge_terminal=true;p.failed=true;
        store.commit(&next,now,"unsent_hedge_cancelled_by_margin_protection")?;*s=next;
    }
    if entry_hedge_retry::prepare(s,store,books,now,accounts)? {return Ok(());}
    let Some(op) = s.pending.clone() else {
        return Ok(());
    };
    let close = op.action == Action::Close;
    ensure!(
        !close || op.first_venue == Venue::Lighter,
        "unsupported close leg ordering"
    );
    let (which, existing, new) = if !op.first_terminal {
        (
            0,
            op.first.clone(),
            if op.first.is_none() {
                Some(request(
                    s,
                    books,
                    op.first_venue,
                    s.direction.side(op.first_venue, op.action),
                    op.requested_units,
                    close,
                    "first",
                    now,
                ))
            } else {
                None
            },
        )
    } else if op.first_filled == 0 {
        s.finish_operation(now)?;
        store.commit(s, now, "operation_empty")?;
        return Ok(());
    } else if close_alignment_needed(s,&op,books)
    {
        // Preserve unknown request identities. A new reducing alignment uses
        // the unfilled original reservation, then hedges the actual total fill.
        if op.align_close_terminal {
            s.status = Status::NeedsAttention;
            s.reason = ALIGNMENT_HALT.into();
            let p = s.pending.as_mut().unwrap();
            p.repair_retry_after_ms.get_or_insert(now.saturating_add(retry_delay(p.repair_attempt)));
            store.commit(s, now, "unresolved_close_alignment")?;
            return Ok(());
        }
        (
            4,
            op.align_close.clone(),
            if op.align_close.is_none() {
                Some(request(
                    s,
                    books,
                    Venue::Lighter,
                    s.direction.open_side(Venue::Lighter).opposite(),
                    close_alignment_units(s)?,
                    true,
                    "align-close",
                    now,
                ))
            } else {
                None
            },
        )
    } else if !op.hedge_terminal {
        let q = if op.hedge_venue() == Venue::Entropy {
            op.first_filled / s.config.common_step() * s.config.common_step()
        } else {
            op.first_filled - op.hedge_filled
        };
        (
            1,
            op.hedge.clone(),
            if op.hedge.is_none() {
                Some(request(
                    s,
                    books,
                    op.hedge_venue(),
                    s.direction.side(op.hedge_venue(), op.action),
                    q,
                    close,
                    "hedge",
                    now,
                ))
            } else {
                None
            },
        )
    } else if !close
        && op.first_venue == Venue::Entropy
        && op.hedge_filled % s.config.common_step() != 0
        && op.unwind_hedge_filled < op.hedge_filled
    {
        // An IOC on the finer-precision venue can still partially fill a
        // non-common quantity. Unwind this operation's entire Lighter fill,
        // then unwind the Entropy first leg, without touching older inventory.
        if op.unwind_hedge_terminal {
            s.status = Status::NeedsAttention;
            s.reason = UNWIND_HALT.into();
            let p = s.pending.as_mut().unwrap();
            p.repair_retry_after_ms.get_or_insert(now.saturating_add(retry_delay(p.repair_attempt)));
            store.commit(s, now, "unresolved_hedge_unwind")?;
            return Ok(());
        }
        (
            3,
            op.unwind_hedge.clone(),
            if op.unwind_hedge.is_none() {
                Some(request(
                    s,
                    books,
                    Venue::Lighter,
                    s.direction.open_side(Venue::Lighter).opposite(),
                    op.hedge_filled - op.unwind_hedge_filled,
                    true,
                    "unwind-hedge",
                    now,
                ))
            } else {
                None
            },
        )
    } else if op.first_filled > op.paired_filled() + op.repair_filled {
        if s.deferred_rules_recovery && op.repair.is_none() && !op.repair_terminal
            && close && op.repair_attempt>0 && accounts.is_none() {
            // A restart between reconciliation and dispatch invalidates the
            // earlier evidence. There is no submitted request to look up.
            let p=s.pending.as_mut().unwrap();
            p.repair_terminal=true;
            p.recovery_wait_reason=minimum_close::WAIT.into();
            p.repair_retry_after_ms=Some(now.saturating_add(REPAIR_RETRY_DELAY_MS));
            s.status=Status::NeedsAttention;
            s.reason=RESIDUAL_HALT.into();
            store.commit(s,now,"retry_requires_fresh_accounts")?;
            return Ok(());
        }
        if op.repair_terminal {
            s.status = Status::NeedsAttention;
            s.reason = RESIDUAL_HALT.into();
            let p = s.pending.as_mut().unwrap();
            p.repair_retry_after_ms.get_or_insert(now.saturating_add(retry_delay(p.repair_attempt)));
            store.commit(s, now, "unresolved_residual")?;
            return Ok(());
        }
        let venue = if close {
            op.hedge_venue()
        } else {
            op.first_venue
        };
        (
            2,
            op.repair.clone(),
            if op.repair.is_none() {
                Some(request(
                    s,
                    books,
                    venue,
                    s.direction.open_side(venue).opposite(),
                    op.first_filled - op.paired_filled() - op.repair_filled,
                    true,
                    "repair",
                    now,
                ))
            } else {
                None
            },
        )
    } else {
        s.finish_operation(now)?;
        store.commit(s, now, "operation_matched")?;
        return Ok(());
    };
    let is_new = existing.is_none();
    let req = if let Some(req) = existing {
        req
    } else {
        match new.unwrap() {
            Ok(req) => req,
            Err(error) => {
                if error.to_string()==MINIMUM_CLOSE_HALT {
                    let p=s.pending.as_mut().unwrap();
                    p.align_close_terminal=true;p.recovery_wait_reason=MINIMUM_CLOSE_HALT.into();
                    p.repair_retry_after_ms=None;
                    s.status=Status::NeedsAttention;s.reason=MINIMUM_CLOSE_HALT.into();
                    store.commit(s,now,"close_minimum_requires_reconciliation")?;
                    return Ok(());
                }
                if which == 0 && close && error.to_string() == "book disconnected or stale" {
                    s.reason = "protective close waiting for fresh first-leg book".into();
                    store.commit(s, now, "waiting_close_quote")?;
                    return Ok(());
                }
                if which != 0 && error.to_string() == "book disconnected or stale" {
                    let started = *s
                        .pending
                        .as_mut()
                        .unwrap()
                        .quote_wait_started_ms
                        .get_or_insert(now);
                    if now.saturating_sub(started) <= s.config.operation_timeout_ms {
                        s.reason =
                            "waiting within phase deadline for fresh hedge/repair book".into();
                        store.commit(s, now, "waiting_phase_quote")?;
                        return Ok(());
                    }
                }
                let p = s.pending.as_mut().unwrap();
                // A bounded hedge retry may still complete this entry. Only
                // reducing compensation marks it as a failed operation.
                if !(which==1 && p.action==Action::Open && p.entry_hedge_retry.is_some()) {
                    p.failed = true;
                }
                if matches!(which,2|3|4) {
                    p.recovery_slippage_bps=recovery_slippage(p);
                    p.recovery_wait_reason=error.to_string();
                }
                p.quote_wait_started_ms = None;
                match which {
                    0 => p.first_terminal = true,
                    1 => p.hedge_terminal = true,
                    2 => p.repair_terminal = true,
                    4 => p.align_close_terminal = true,
                    _ => p.unwind_hedge_terminal = true,
                };
                s.status = Status::RecoveringExposure;
                s.reason = format!("protected request unavailable: {error}");
                store.commit(s, now, "pre_dispatch_rejected")?;
                return Ok(());
            }
        }
    };
    if is_new {
        if s.deferred_rules_recovery && which==2 && op.repair_attempt>0 {
            minimum_close::verified_accounts(s,accounts.context("missing verified recovery evidence")?,now)?;
        }
        if which == 0 && !close { s.entry_funding_wait = None; }
        let p = s.pending.as_mut().unwrap();
        if matches!(which,2|3|4) {
            p.recovery_slippage_bps=recovery_slippage(p);
            p.recovery_wait_reason.clear();
        }
        p.quote_wait_started_ms = None;
        match which {
            0 => p.first = Some(req.clone()),
            1 => p.hedge = Some(req.clone()),
            4 => {
                p.align_close = Some(req.clone());
            }
            2 => {
                p.repair = Some(req.clone());
                p.failed = true;
            }
            _ => {
                p.unwind_hedge = Some(req.clone());
                p.failed = true;
            }
        };
        // Write-ahead attempt marker survives a crash between send and acknowledgement.
        store.commit(s, now, "attempt_started")?;
    }
    let result = if is_new {
        workers[req.venue.index()].submit(req.clone()).await
    } else {
        workers[req.venue.index()].lookup_reconciled(req.clone(),
            venue::LookupEvidence::from_snapshot(s, &req)).await
    };
    match result {
        Ok(result) => {
            let mut next = s.clone();
            match apply(&mut next, which, &req, result) {
                Ok(()) => *s = next,
                Err(e) => {
                    s.status = Status::NeedsAttention;
                    s.reason = format!("invalid authenticated fill evidence: {e}");
                }
            }
        }
        Err(error) => {
            s.status = Status::RecoveringExposure;
            s.reason = format!("order result unknown; query only: {error}");
        }
    }
    // The signed order still expires at expires_ms. Only read-only lookup
    // continues through this grace period; no duplicate submission is allowed.
    if now
        > req
            .signed_expires_ms
            .unwrap_or(req.expires_ms)
            .saturating_add(60_000)
        && s.status == Status::RecoveringExposure
    {
        s.status = Status::NeedsAttention;
        s.reason = "order unresolved past execution deadline; reconciliation required".into();
    }
    store.commit(s, now, "order_observed")?;
    Ok(())
}

/// Background recovery after a transport timeout: look up only a persisted
/// unresolved request. This function cannot construct or submit an order.
pub async fn recheck_timed_out(
    s: &mut Snapshot,
    store: &mut Store,
    workers: &[AccountWorker; 2],
    now: u64,
) -> Result<String> {
    ensure!(!parallel_entry::active(s) && !parallel_close::active(s), "parallel operation owns lookup");
    ensure!(
        s.status == Status::NeedsAttention
            && s.reason
                .starts_with("order unresolved past execution deadline"),
        "not a transport-timeout halt"
    );
    let p = s
        .pending
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing pending request"))?;
    ensure!(p.minimum_recovery.is_none(), "minimum close owns recovery");
    let (which, r) = if !p.first_terminal {
        (0, p.first.as_ref())
    } else if p.align_close.is_some() && !p.align_close_terminal {
        (4, p.align_close.as_ref())
    } else if !p.hedge_terminal {
        (1, p.hedge.as_ref())
    } else if p.unwind_hedge.is_some() && !p.unwind_hedge_terminal {
        (3, p.unwind_hedge.as_ref())
    } else {
        (2, p.repair.as_ref())
    };
    let r = r.context("no persisted request to query")?.clone();
    let result = workers[r.venue.index()].lookup_reconciled(r.clone(),
        venue::LookupEvidence::from_snapshot(s, &r)).await?;
    let mut lookup_note = result.reason.clone();
    let mut next = s.clone();
    match apply(&mut next, which, &r, result) {
        Ok(()) => {
            let terminal = match which {
                0 => next.pending.as_ref().unwrap().first_terminal,
                1 => next.pending.as_ref().unwrap().hedge_terminal,
                2 => next.pending.as_ref().unwrap().repair_terminal,
                4 => next.pending.as_ref().unwrap().align_close_terminal,
                _ => next.pending.as_ref().unwrap().unwind_hedge_terminal,
            };
            if terminal {
                next.status = Status::Recovering;
            } else {
                next.status = Status::NeedsAttention;
                next.reason = s.reason.clone();
            }
        }
        Err(e) => {
            next = s.clone();
            next.reason = format!("invalid authenticated fill evidence: {e}");
            lookup_note = next.reason.clone();
        }
    }
    store.commit(&next, now, "timed_out_request_rechecked")?;
    *s = next;
    Ok(lookup_note)
}
