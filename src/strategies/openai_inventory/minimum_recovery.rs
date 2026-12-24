//! A partial reduction below venue minimum can require one temporary
//! increase on the deficient venue. It never becomes a strategy lot.
//! An entry rollback may leave one such remainder on each venue.
use super::*;
use std::sync::RwLock;

const E: Venue = Venue::Entropy;
const L: Venue = Venue::Lighter;
const WAIT: &str = "小额配平等待行情、深度或账户核对";
const QUERY: &str = "正在核对小额配平原单，未确认前不会重复下单";
const DUST: &str = "合并减仓后剩余数量不足最低金额，等待可直接减仓，不再补单";
const BLOCKED: &str = "小额补单已连续拒绝或资金受限，暂停补单，仍检查能否直接减仓";
const MAX_ADD_ATTEMPTS: u32 = 4;

pub(crate) fn active(s: &Snapshot) -> bool {
    s.pending.as_ref().is_some_and(|p| p.minimum_recovery.is_some())
}

fn direction(s: &Snapshot, venue: Venue, reduce: bool) -> Side {
    s.direction.side(venue, if reduce { Action::Close } else { Action::Open })
}

fn name(reduce: bool, n: u32) -> String {
    format!("min-{}-{n}", if reduce { "exit" } else { "add" })
}

fn entry_leg(v: Venue) -> &'static str {
    if v == L { "entry-l-v2-" } else { "entry-e-v2-" }
}

// Only the net reductions of *completed* bridges belong in the ordinary
// rollback counters. Until a fresh post-fill account check, the active
// bridge is tracked separately, even if its last exit has been observed.
pub(super) fn entry_totals(s: &Snapshot) -> Result<[i64; 2]> {
    let p = s.pending.as_ref().context("missing parallel entry")?;
    ensure!(p.parallel_entry.is_some() && p.action == Action::Open && !p.id.is_empty(),
        "missing parallel entry identity");
    let prefix = format!("{}-v2-entry-", p.id);
    let mut added = [0i64; 2];
    let mut exited = [0i64; 2];
    let mut add_order = [None; 2];
    for (key, f) in &s.fills {
        let Some(suffix) = f.order_id.strip_prefix(&prefix) else { continue };
        if suffix == "complete" { continue; }
        let v = f.venue;
        let i = v.index();
        let leg = if v == L { "l-v2-min-" } else { "e-v2-min-" };
        let (kind, number) = suffix.strip_prefix(leg).and_then(|x|x.split_once('-'))
            .context("unrecognized entry minimum execution")?;
        let n = number.parse::<u32>()?;
        let reduce = kind == "exit";
        ensure!(n > 0 && n.to_string() == number && (reduce || kind == "add")
            && !f.id.is_empty() && *key == format!("{v:?}:{}", f.id)
            && f.side == direction(s, v, reduce) && f.units > 0
            && f.units % s.config.market.venue_step(v) == 0 && f.price > Decimal::ZERO
            && s.fill_opening.get(key) == Some(&!reduce),
            "invalid entry minimum execution");
        if let Some(m) = p.minimum_recovery.as_ref().filter(|m|m.venue() == v) {
            ensure!(if reduce { n <= m.exit_attempts } else { n == m.add_attempts },
                "unreserved entry minimum execution");
        }
        let units = if reduce {
            &mut exited[i]
        } else {
            ensure!(n <= MAX_ADD_ATTEMPTS && *add_order[i].get_or_insert(n) == n,
                "more than one filled entry minimum add");
            &mut added[i]
        };
        *units = units.checked_add(f.units).context("entry minimum execution overflow")?;
    }
    let mut totals = [0; 2];
    for v in [L, E] {
        let i = v.index();
        if let Some(m) = p.minimum_recovery.as_ref().filter(|m|m.venue() == v) {
            ensure!(added[i] == m.added_units && exited[i] == m.exited_units,
                "entry minimum receipt mismatch");
        } else if added[i] != 0 || exited[i] != 0 {
            ensure!(exited[i] > added[i], "unfinished entry minimum rollback");
            totals[i] = exited[i] - added[i];
        }
    }
    Ok(totals)
}

fn check_entry(s: &Snapshot, p: &Operation, m: &MinimumRecovery) -> Result<i64> {
    let state = p.parallel_entry.as_ref().context("missing parallel entry")?;
    let v = m.venue();
    let step = s.config.market.venue_step(v);
    ensure!(s.config.auto_neutralize && s.config.market.is_openai()
        && s.live_orphan.is_none() && !emergency_exit::active(s) && s.liquidation_protection.is_none()
        && state.rollback && p.action == Action::Open && p.first_venue == E && p.parallel_close.is_none()
        && p.first_terminal && p.hedge_terminal && p.align_close.is_none()
        && (state.completion.is_none() || state.completion_terminal)
        && (p.repair.is_none() || p.repair_terminal)
        && (p.unwind_hedge.is_none() || p.unwind_hedge_terminal)
        && m.original_units > 0 && m.original_units % step == 0 && m.add_attempts <= MAX_ADD_ATTEMPTS
        && m.added_units >= 0 && m.added_units % step == 0
        && m.exited_units >= 0 && m.exited_units % step == 0, "unverified entry minimum recovery");
    parallel_entry::verify(s, p)?;
    let common = s.config.common_step();
    let target = p.first_filled.min(p.hedge_filled) / common * common;
    let (opened, withdrawn) = if m.lighter { (p.hedge_filled, p.unwind_hedge_filled) }
        else { (p.first_filled, p.repair_filled) };
    let total = m.original_units.checked_add(m.added_units).context("entry minimum quantity overflow")?;
    ensure!(opened.checked_sub(withdrawn).and_then(|q|q.checked_sub(target)) == Some(m.original_units)
        && m.exited_units <= total && (target > 0 || s.paired_units() > 0),
        "entry minimum exceeds unpaired units");
    let remaining = total - m.exited_units;
    if let Some(r) = &m.current {
        if m.lighter { lighter_vwap::verify(s, r, &[])?; }
        let prefix = format!("{}-v2-{}", p.id, entry_leg(v));
        check_current(s, m, r, remaining, &prefix)?;
    }
    Ok(remaining)
}

// Verify durable evidence, including on reload, without treating an account
// balance change as a fill. A prior repair may have closed part of the gap.
fn check(s: &Snapshot, m: &MinimumRecovery) -> Result<i64> {
    let p = s.pending.as_ref().context("missing original close")?;
    if p.parallel_entry.is_some() { return check_entry(s, p, m); }
    let venue = m.venue();
    let step = s.config.market.venue_step(venue);
    let common = s.config.common_step();
    ensure!(s.config.auto_neutralize && s.live_orphan.is_none() && !emergency_exit::active(s)
        && s.liquidation_protection.is_none() && !p.id.is_empty() && p.action == Action::Close
        && p.first_venue == L && p.first_terminal && p.hedge_terminal
        && p.repair_terminal && p.unwind_hedge.is_none() && p.unwind_hedge_filled == 0
        && p.entry_hedge_retry.is_none() && !s.closed_lot_allocations.contains_key(&p.id)
        && p.first_filled >= 0 && p.hedge_filled >= 0 && p.repair_filled >= 0
        && m.original_units > 0 && m.add_attempts <= MAX_ADD_ATTEMPTS
        && m.original_units % step == 0 && m.added_units >= 0 && m.added_units % step == 0
        && m.exited_units >= 0 && m.exited_units % step == 0,
        "unverified minimum close");
    let entropy = p.hedge_filled.checked_add(p.repair_filled).context("invalid entropy quantity")?;
    let closed = if m.lighter {
        // Only a journaled parallel close can leave Lighter behind. In
        // particular this is never an entry repair or an emergency order.
        ensure!(s.config.market.is_openai() && p.parallel_close.is_some()
            && p.repair.is_none() && p.align_close.is_none()
            && entropy - p.first_filled == m.original_units, "invalid Lighter minimum deficit");
        let mut op = p.clone();
        op.minimum_recovery = Some(m.clone());
        accounting::verify_parallel_close_receipts(s, &op)?;
        entropy
    } else {
        ensure!(p.failed && p.first_filled - entropy == m.original_units, "invalid Entropy minimum deficit");
        p.first_filled
    };
    let held = s.paired_units();
    let total = m.original_units.checked_add(m.added_units).context("invalid quantity")?;
    ensure!(held > closed && closed <= p.requested_units && closed % common == 0
        && m.exited_units <= total, "invalid minimum reduction");
    let remaining = total - m.exited_units;
    let target = held - closed;
    for v in [L, E] {
        let owned = target.checked_add(if v == venue {remaining} else {0}).context("invalid position")?;
        ensure!(s.positions[v.index()].units == s.direction.open_side(v).sign() * owned,
            "minimum recovery position mismatch");
    }
    let mut lots = std::collections::BTreeSet::new();
    let mut reserved = 0;
    for a in &p.close_allocations {
        ensure!(a.units > 0 && a.units % common == 0 && lots.insert(&a.lot_id)
            && a.units <= p.requested_units - reserved
            && s.lots.iter().any(|l|l.id == a.lot_id && l.units >= a.units)
            && p.close_lot_id.as_ref().is_none_or(|id|id == &a.lot_id), "invalid minimum close allocation");
        reserved += a.units;
    }
    ensure!(reserved == p.requested_units, "unowned minimum close");
    let prefix = format!("{}-v2-", p.id);
    if !m.lighter {
        verify_entropy(s, p, m, &prefix)?;
    }
    if let Some(r)=&m.current {
        check_current(s, m, r, remaining, &prefix)?;
    }
    Ok(remaining)
}

fn check_current(s:&Snapshot,m:&MinimumRecovery,r:&OrderRequest,remaining:i64,prefix:&str)->Result<()> {
    let venue=m.venue();
    let step=s.config.market.venue_step(venue);
    let n=if r.reduce_only {m.exit_attempts} else {m.add_attempts};
    let seen:i64=s.fills.values().filter(|f|f.order_id==r.id).map(|f|f.units).sum();
    ensure!(n>0 && r.id==format!("{prefix}{}",name(r.reduce_only,n)) && r.venue==venue
        && r.side==direction(s,venue,r.reduce_only) && r.units>0 && r.units%step==0 && r.limit>Decimal::ZERO
        && seen<=r.units && if r.reduce_only {r.units-seen==remaining}
            // A previous terminal zero-fill reduction consumes an ID, not exposure.
            else {seen==m.added_units && m.exited_units==0},
        "minimum request identity mismatch");
    Ok(())
}

// Serial and legacy Entropy bridges predate the parallel receipt ledger.
fn verify_entropy(s:&Snapshot,p:&Operation,m:&MinimumRecovery,prefix:&str)->Result<()> {
    let valid = |r:&OrderRequest, v, suffix:&str| r.id == format!("{prefix}{suffix}") && r.venue==v
        && r.side == s.direction.side(v,Action::Close) && r.reduce_only && r.units > 0
        && r.units<=p.requested_units && r.limit>Decimal::ZERO;
    let repair_id = |suffix:&str| suffix == "repair" || suffix.strip_prefix("repair-")
        .and_then(|x|x.parse::<u32>().ok()).is_some_and(|n|n>0 && n<=p.repair_attempt && suffix==format!("repair-{n}"));
    ensure!(p.first.as_ref().is_some_and(|r|valid(r,Venue::Lighter,"first"))
        && p.align_close.as_ref().is_none_or(|r|p.align_close_terminal && r.reduce_only
            && r.venue==Venue::Lighter && r.side==s.direction.side(Venue::Lighter,Action::Close))
        && p.hedge.as_ref().is_none_or(|r|valid(r,E,"hedge"))
        && p.repair.as_ref().is_none_or(|r| r.id.strip_prefix(prefix).is_some_and(|x|repair_id(x) && valid(r,E,x))),
        "invalid minimum close request");
    let mut aligned = 0i64;
    let mut counts = [0i64;5];
    let mut first_value = Decimal::ZERO;
    for f in s.fills.values().filter(|f| f.order_id==p.id || f.order_id.starts_with(prefix)) {
        let suffix=f.order_id.strip_prefix(prefix).context("unknown close fill")?;
        let (slot,v,side) = match suffix {
            "first" => (0,Venue::Lighter,s.direction.side(Venue::Lighter,Action::Close)),
            x if x=="align-close" || x.strip_prefix("align-close-").and_then(|n|n.parse::<u32>().ok())
                .is_some_and(|n|n>0 && n<=p.repair_attempt && x==format!("align-close-{n}")) => {
                aligned=aligned.checked_add(f.units).context("alignment overflow")?;
                (0,Venue::Lighter,s.direction.side(Venue::Lighter,Action::Close))
            }
            "hedge" if p.hedge.is_some() => (1,E,direction(s,E,true)),
            x if repair_id(x) => (2,E,direction(s,E,true)),
            x if m.add_attempts>0 && x==name(false,m.add_attempts) => (3,E,direction(s,E,false)),
            x if x.strip_prefix("min-exit-").and_then(|n| n.parse::<u32>().ok())
                .is_some_and(|n| n>0 && n<=m.exit_attempts && x==name(true,n)) => (4,E,direction(s,E,true)),
            _ => anyhow::bail!("unrecognized minimum close fill"),
        };
        ensure!(f.venue==v && f.side==side && f.units>0 && f.units%s.config.market.venue_step(v)==0
            && f.price>Decimal::ZERO, "wrong minimum close fill");
        counts[slot]=counts[slot].checked_add(f.units).context("quantity overflow")?;
        if slot==0 {first_value+=f.price*Decimal::from(f.units);}
    }
    ensure!(aligned==p.align_close_filled && counts==[p.first_filled,p.hedge_filled,p.repair_filled,m.added_units,m.exited_units]
        && first_value==p.first_value, "minimum close receipts disagree");
    Ok(())
}

fn price(s:&Snapshot,v:Venue,b:&Book,side:Side,bps:u32)->Result<Decimal>{
    let limit=protected_price_bound(s,b,v,side,Decimal::from(bps))?;
    s.config.market.protected_price(v,limit,side==Side::Buy)
}

pub(crate) fn candidate(s:&Snapshot,books:&[Book;2],now:u64)->bool {
    let Some(p)=&s.pending else {return false};
    if s.status!=Status::NeedsAttention || p.action!=Action::Close || p.first_venue!=Venue::Lighter
        || recovery_phase(s)!=Some(RecoveryPhase::Repair) || !s.config.auto_neutralize
        || !p.repair_retry_after_ms.is_some_and(|t|t<=now)
        || s.loss_stop.is_some() || s.close_requested || s.stop_after_close || s.entry_margin_block.is_some()
        || books.iter().any(|b|b.validate(now,s.config.book_max_age_ms).is_err()) {return false;}
    if p.recovery_wait_reason!=minimum_close::WAIT && !(p.recovery_wait_reason.contains("Order must have minimum value")
        && p.repair.as_ref().is_some_and(|r|matches!(legal_reduction(s,E,r.side,r.units,r.limit),Ok(false)))) {
        return false;
    }
    let left=p.first_filled-p.paired_filled()-p.repair_filled;
    let side=direction(s,E,true);
    price(s,E,&books[1],side,next_recovery_slippage(p)).is_ok_and(|limit|
        left>0 && left%s.config.common_step()==0 && s.config.quantity(left)*limit<Decimal::TEN)
}

fn request(s:&Snapshot,v:Venue,books:&[Book;2],now:u64,reduce:bool,qty:i64,n:u32,bps:u32)->Result<OrderRequest>{
    let side=direction(s,v,reduce);
    let mut suffix=name(reduce,n);
    if s.pending.as_ref().is_some_and(|p|p.parallel_entry.is_some()) {
        suffix.insert_str(0,entry_leg(v));
    }
    let mut r=request_with_slippage(s,books,v,side,qty,reduce,&suffix,now,Decimal::from(bps))?;
    let b=&books[v.index()];
    r.limit=price(s,v,b,side,bps)?;
    let (_,worst)=b.vwap(side,qty)?;
    ensure!(if side==Side::Buy {worst<=r.limit} else {worst>=r.limit}, "protected depth");
    ensure!(qty>=s.config.market.minimum_units(v) && s.config.quantity(qty)*r.limit>=Decimal::TEN,
        "minimum order notional");
    Ok(r)
}

fn prospective(s:&Snapshot)->Result<MinimumRecovery>{
    let p=s.pending.as_ref().context("no close")?;
    Ok(p.minimum_recovery.clone().unwrap_or_else(||MinimumRecovery{
        original_units:p.first_filled-p.paired_filled()-p.repair_filled,..Default::default()}))
}

/// Enter only after both opening orders and any completion are terminal.
/// A stale quote, an unknown order or insufficient depth alone never permit
/// an increase. A full-position reduction uses the ordinary rollback path.
pub(super) fn adopt_entry(s:&mut Snapshot, books:&[Book;2], now:u64, venue:Venue, qty:i64)->Result<bool>{
    let p = s.pending.as_ref().context("missing parallel entry")?;
    let state = p.parallel_entry.as_ref().context("missing parallel entry")?;
    ensure!(p.minimum_recovery.is_none() && qty > 0 && entry_totals(s)?[venue.index()] == 0,
        "repeated entry minimum recovery");
    if s.loss_stop.is_some() || s.close_requested || s.stop_after_close || s.entry_margin_block.is_some()
        || books.iter().any(|b| b.validate(now, s.config.book_max_age_ms).is_err()) {
        return Ok(false);
    }
    let side = direction(s, venue, true);
    if legal_reduction(s, venue, side, qty, price(s, venue, &books[venue.index()], side, 0)?)? {
        return Ok(false);
    }
    let m = MinimumRecovery { lighter: venue == L, original_units: qty,
        last_fill_ms: state.observed_ms, ..Default::default() };
    s.pending.as_mut().unwrap().minimum_recovery = Some(m.clone());
    if let Err(error) = check(s, &m) {
        s.pending.as_mut().unwrap().minimum_recovery = None;
        return Err(error);
    }
    annotate(s, WAIT, false);
    Ok(true)
}

/// Adopt one-time dust recovery only when both original
/// orders have settled and the independently verified gap is itself too small.
/// Never top up for a depth shortage, a rounded price or an unknown order.
pub(super) fn adopt_parallel(s: &mut Snapshot, books: &[Book; 2], now: u64) -> Result<bool> {
    let p = s.pending.as_ref().context("missing parallel close")?;
    let gap = p.first_filled - p.hedge_filled - p.repair_filled;
    let m = MinimumRecovery {
        lighter: gap < 0,
        original_units: gap.abs(),
        last_fill_ms: p.parallel_close.as_ref().context("missing parallel close")?.observed_ms,
        ..Default::default()
    };
    let v=m.venue();
    let side=direction(s,v,true);
    ensure!(p.parallel_close.is_some() && p.minimum_recovery.is_none()
        && p.first_terminal && p.hedge_terminal && p.repair.is_none() && p.align_close.is_none()
        && m.original_units > 0, "parallel close still outstanding");
    if s.loss_stop.is_some() || s.close_requested || s.stop_after_close || s.entry_margin_block.is_some()
        || books.iter().any(|b| b.validate(now, s.config.book_max_age_ms).is_err())
        || legal_reduction(s, v, side, m.original_units, price(s,v,&books[v.index()],side,0)?)? {
        return Ok(false);
    }
    let p = s.pending.as_mut().unwrap();
    if !m.lighter { p.failed = true; }
    p.repair_terminal = true;
    check(s, &m)?;
    s.pending.as_mut().unwrap().minimum_recovery = Some(m);
    annotate(s, WAIT, false);
    Ok(true)
}

pub(crate) fn plan(s:&Snapshot, books:&[Book;2], now:u64)->Result<OrderRequest>{
    let m=prospective(s)?;
    let left=check(s,&m)?;
    ensure!(m.current.is_none() && now>=m.retry_after_ms && left>0
        && (active(s) || candidate(s,books,now)), "no eligible minimum recovery");
    let v=m.venue();
    let b=&books[v.index()];
    b.validate(now,s.config.book_max_age_ms)?;
    let exit_bps=next_recovery_slippage(s.pending.as_ref().unwrap());
    let exit_limit=price(s,v,b,direction(s,v,true),exit_bps)?;
    let exit_n=m.exit_attempts.checked_add(1).context("exit counter overflow")?;
    // A tighter sell may still meet $10 when the wider limit would not.
    // Do not add simply because depth is thin or the protected limit rounded down.
    let can_reduce=|bps| -> Result<bool> {
        legal_reduction(s,v,direction(s,v,true),left,price(s,v,b,direction(s,v,true),bps)?)
    };
    if legal_reduction(s,v,direction(s,v,true),left,exit_limit)? || can_reduce(0)? {
        return (exit_bps..=RECOVERY_MAX_SLIPPAGE_BPS).chain((0..exit_bps).rev())
            .find_map(|bps|request(s,v,books,now,true,left,exit_n,bps).ok())
            .context("insufficient protected minimum exit depth");
    }
    ensure!(m.added_units==0 && m.exited_units==0,DUST);
    ensure!(m.add_attempts<MAX_ADD_ATTEMPTS && !m.add_blocked && s.loss_stop.is_none()
        && !s.close_requested && !s.stop_after_close && s.entry_margin_block.is_none(),BLOCKED);
    books[1-v.index()].validate(now,s.config.book_max_age_ms)?;
    let side=direction(s,v,false);
    let add_bps=(RECOVERY_INITIAL_SLIPPAGE_BPS+m.add_attempts).min(RECOVERY_MAX_SLIPPAGE_BPS);
    let add=(add_bps..=RECOVERY_MAX_SLIPPAGE_BPS).find_map(|bps| {
        let limit=price(s,v,b,side,bps).ok()?;
        let base=limit.min(if side==Side::Buy {b.asks[0].price} else {b.bids[0].price});
        // Each temporary order must itself satisfy the venue minimum.
        // Use Lighter's native step even when the gap is below Entropy's step.
        let step=s.config.market.venue_step(v);
        let floor=s.config.market.depth_units(Decimal::TEN.checked_div(base)?).ok()?;
        let mut qty=(floor/step*step).max(s.config.market.minimum_units(v));
        if s.config.quantity(qty)*base<Decimal::TEN {qty=qty.checked_add(step)?;}
        request(s,v,books,now,false,qty,m.add_attempts+1,bps).ok()
    }).context("insufficient protected minimum add depth")?;
    let qty=add.units;
    // Verify both sides of the temporary round trip before adding exposure.
    let combined=left.checked_add(qty).context("exit overflow")?;
    let exit=(exit_bps..=RECOVERY_MAX_SLIPPAGE_BPS)
        .find_map(|bps|request(s,v,books,now,true,combined,exit_n,bps).ok())
        .context("insufficient protected combined exit depth")?;
    let risk_price=add.limit.max(b.asks[0].price);
    let fee=if m.lighter {s.config.fee_lighter} else {s.config.fee_entropy};
    let cost=s.config.quantity(qty)*((add.limit-exit.limit).abs()+(risk_price+exit.limit)*fee);
    ensure!(s.config.quantity(qty)*risk_price<=s.config.group_notional
        && s.config.quantity(s.positions[v.index()].units.abs()+qty)*risk_price<=s.config.max_notional_per_venue
        && s.risk_valuation(books,now)?.estimated_total_pnl-cost > -s.config.max_loss_usdc,
        "minimum recovery risk limits");
    Ok(add)
}

fn save(s:&mut Snapshot,store:&mut Store,next:Snapshot,now:u64,event:&str)->Result<()>{
    store.commit(&next,now,event)?;
    *s=next;
    Ok(())
}

fn annotate(s:&mut Snapshot,reason:&str,attention:bool){
    s.status=if attention {Status::NeedsAttention} else {Status::RecoveringExposure};
    s.reason=reason.into();
    let p=s.pending.as_mut().unwrap();
    p.minimum_recovery.as_mut().unwrap().reason=reason.into();
    if p.repair.is_some() || !s.deferred_rules_recovery {p.recovery_wait_reason.clear();}
}

fn reserve(s:&mut Snapshot, store:&mut Store, a:&[AccountEvidence;2], books:&[Book;2], now:u64)->Result<OrderRequest>{
    minimum_close::verified_accounts(s,a,now)?;
    let mut m=prospective(s)?;
    ensure!(a.iter().all(|x|x.observed_ms>=m.last_fill_ms),"waiting for account update");
    let r=plan(s,books,now)?;
    let mut next=s.clone();
    if r.reduce_only {
        m.exit_attempts+=1;
        next.pending.as_mut().unwrap().recovery_slippage_bps=next_recovery_slippage(s.pending.as_ref().unwrap());
    }else{
        ensure!(s.funding_synced_ms>0 && s.funding_synced_ms<=now && now-s.funding_synced_ms<=90_000,
            "临时补单前等待资金费核对");
        let i=r.venue.index();
        let account=&a[i];
        let fee=if m.lighter {s.config.fee_lighter} else {s.config.fee_entropy};
        if m.lighter {
            entry_margin::check_account(account,&s.config,r.units,r.limit,r.side)?;
        }
        let notional=s.config.quantity(r.units)*r.limit.max(books[i].asks[0].price);
        ensure!(account.isolated && account.leverage==s.config.leverage && account.equity>Decimal::ZERO
            && account.position_units.signum()==r.side.sign()
            && account.free_margin>=s.config.min_free_margin + notional/Decimal::from(s.config.leverage)
                + notional*fee,
            "{:?} 临时补单的逐仓、杠杆或可用资金检查未通过",r.venue);
        if let Some(liq)=account.liquidation_price.filter(|x|*x>Decimal::ZERO) {
            let mark=books[i].mid().context("missing recovery price")?;
            ensure!((mark-liq)*Decimal::from(r.side.sign())>mark*Decimal::new(5,2),"{:?} 临近强平，禁止临时补单",r.venue);
        }
        m.add_attempts+=1;
    }
    m.current=Some(r.clone());
    m.retry_after_ms=now.saturating_add(REPAIR_RETRY_DELAY_MS);
    next.pending.as_mut().unwrap().minimum_recovery=Some(m);
    annotate(&mut next,QUERY,false);
    check(&next,&prospective(&next)?)?;
    // A restart after this commit can only query this ID. Even a crash
    // before the worker picked up the intent cannot authorize another add.
    save(s,store,next,now,"minimum_attempt_started")?;
    Ok(r)
}

fn apply_receipt(s:&mut Snapshot, result:OrderResult, now:u64)->Result<()> {
    let mut m=prospective(s)?;
    check(s,&m)?;
    let r=m.current.as_ref().context("no pending minimum order")?;
    let created=result.exchange_created_ms.map(|at|r.verified_exchange_created(at)).transpose()?.unwrap_or(r.created_ms);
    if result.terminal {
        // A terminal order must include its complete fill history.
        // A shorter or inconsistent history cannot replace an earlier receipt.
        ensure!(s.fills.values().filter(|f|f.order_id==r.id)
            .all(|known|result.fills.contains(known)), "terminal history omits known minimum fill");
    }
    if m.lighter {
        lighter_vwap::verify(s,r,&result.fills)?;
    }
    for f in &result.fills {
        ensure!(f.venue==r.venue && f.order_id==r.id && f.side==r.side && f.units>0
            && f.units<=r.units && f.units%s.config.market.venue_step(r.venue)==0 && f.price>Decimal::ZERO
            && (m.lighter || if f.side==Side::Buy {f.price<=r.limit} else {f.price>=r.limit})
            && f.time_ms>=created.saturating_sub(1_000) && f.time_ms<=r.signed_expiry().saturating_add(300_000),
            "unverified minimum fill");
        if s.record_fill(f,r.arrival_mid)? {
            let counter=if r.reduce_only {&mut m.exited_units} else {&mut m.added_units};
            *counter=counter.checked_add(f.units).context("minimum fill overflow")?;
            m.last_fill_ms=now;
        }
    }
    let filled:i64=s.fills.values().filter(|f|f.order_id==r.id).map(|f|f.units).sum();
    ensure!(filled<=r.units, "minimum order overfill");
    let terminal=result.terminal;
    let overdue=now>r.signed_expiry().saturating_add(60_000);
    let reduce=r.reduce_only;
    if terminal {
        if !reduce && filled==0 && result.rejection.is_some() {m.add_blocked=true;}
        m.current=None;
    }
    // The parallel entry verifier rebuilds all quantities from the snapshot.
    // This is an uncommitted candidate; the caller discards it on any error.
    let entry = s.pending.as_ref().unwrap().parallel_entry.is_some();
    if entry {
        // A terminal lookup may repeat a fill from an earlier poll. Require
        // account evidence from after the final observation in that case too.
        if terminal { m.last_fill_ms=m.last_fill_ms.max(now); }
        s.pending.as_mut().unwrap().minimum_recovery=Some(m.clone());
    }
    let left=check(s,&m)?;
    let immediate=terminal && (left==0 || !reduce && filled>0);
    m.retry_after_ms=if immediate {now} else {now.saturating_add(REPAIR_RETRY_DELAY_MS)};
    let (msg,attention)=if !terminal {(QUERY,overdue)}
        else if left==0 && entry {("开仓小额余量已退回，等待两平台持仓核对",false)}
        else if left==0 {("小额平仓已成交，等待两平台持仓核对",false)}
        else if m.added_units>0 {("小额补单已成交，仅减仓配平剩余差额",false)}
        else if m.add_blocked || m.add_attempts>=MAX_ADD_ATTEMPTS {(BLOCKED,true)}
        else {("小额配平未成交，核对后再试",false)};
    s.pending.as_mut().unwrap().minimum_recovery=Some(m);
    annotate(s,msg,attention);
    Ok(())
}

fn finish(s:&mut Snapshot, store:&mut Store, a:&[AccountEvidence;2], now:u64)->Result<()> {
    let m=prospective(s)?;
    ensure!(m.current.is_none() && check(s,&m)?==0
        && a.iter().all(|x|x.observed_ms>=m.last_fill_ms),"minimum close not confirmed");
    minimum_close::verified_accounts(s,a,now)?;
    let mut next=s.clone();
    // Only the original deficit belongs to the reserved lot. Temporary fills
    // are already in the cash/fee ledger, never in its strategy quantity.
    let p=next.pending.as_mut().unwrap();
    if let Some(entry) = &mut p.parallel_entry {
        let withdrawn = if m.lighter { &mut p.unwind_hedge_filled } else { &mut p.repair_filled };
        *withdrawn = withdrawn.checked_add(m.original_units).context("entry rollback overflow")?;
        entry.observed_ms = now;
        p.minimum_recovery = None;
        next.status = Status::Recovering;
        next.reason = "开仓小额余量已退回，正在核对两边成交".into();
        parallel_entry::verify(&next, next.pending.as_ref().unwrap())?;
        next.assert_reconciled(a)?;
        return save(s,store,next,now,"minimum_entry_rollback_reconciled");
    }
    if m.lighter {
        p.first_filled+=m.original_units;
        next.reason="Lighter 小额差额已配平，两平台持仓已核对".into();
    } else {
        p.repair_filled+=m.original_units;
    }
    next.finish_operation(now)?;
    next.assert_reconciled(a)?;
    save(s,store,next,now,"minimum_close_reconciled")
}

fn wait(s:&mut Snapshot, store:&mut Store, now:u64, msg:&str, attention:bool)->Result<bool>{
    if active(s) && (s.reason!=msg || (s.status==Status::NeedsAttention)!=attention) {
        let mut next=s.clone();
        annotate(&mut next,msg,attention);
        save(s,store,next,now,"minimum_wait")?;
    }
    Ok(false)
}

// One actor turn, at most one submit. Finalization also requires an independent
// REST read after the last receipt. No quote is required to look up or finalize.
pub(crate) async fn advance(
    s:&mut Snapshot,store:&mut Store,workers:&[AccountWorker;2],books:&RwLock<[Book;2]>,
    accounts:&mut Option<[AccountEvidence;2]>,note:&mut String,
)->Result<bool>{
    let now=workers[0].now_ms();
    let m=prospective(s)?;
    if now<m.retry_after_ms {return Ok(false);}
    let left=check(s,&m)?;
    if !active(s) {
        // Freeze the verified deficit once. The old repair path must stay
        // disabled even if quotes change before this turn's REST call returns.
        if !candidate(s,&books.read().unwrap(),now) {return Ok(false);}
        let mut next=s.clone();
        next.pending.as_mut().unwrap().minimum_recovery=Some(m.clone());
        annotate(&mut next,WAIT,false);
        save(s,store,next,now,"minimum_close_reserved")?;
    }
    let (r,result)=if let Some(r)=m.current {
        let evidence=venue::LookupEvidence::from_snapshot(s,&r);
        let result=workers[r.venue.index()].lookup_reconciled(r.clone(),evidence).await;
        (r,result)
    }else{
        if left>0 {
            if let Err(e)=plan(s,&books.read().unwrap(),now) {
                *note=e.to_string();
                let msg=match note.as_str() {DUST=>DUST,BLOCKED=>BLOCKED,_=>WAIT};
                return wait(s,store,now,msg,msg!=WAIT);
            }
        }
        let verified=match venue::fresh_reconciled_accounts(workers,s.config.account_max_age_ms).await {
            Ok(a)=>a,
            Err(e)=>{*note=e.to_string();return wait(s,store,workers[0].now_ms(),WAIT,true);}
        };
        let at=workers[0].now_ms();
        *accounts=Some(verified.clone());
        if let Err(e)=minimum_close::verified_accounts(s,&verified,at) {
            *note=e.to_string();
            return wait(s,store,at,"小额配平等待两平台持仓、挂单和账本一致",true);
        }
        if left==0 {
            finish(s,store,&verified,at)?;
            note.clear();
            return Ok(true);
        }
        let fresh=books.read().unwrap().clone();
        let req=match reserve(s,store,&verified,&fresh,at) {
            Ok(r)=>r,
            Err(e) if e.to_string().contains("persistence failure")=>return Err(e),
            Err(e)=>{*note=e.to_string();return wait(s,store,at,WAIT,true);}
        };
        let i=req.venue.index();
        let expected=(m.lighter || s.pending.as_ref().unwrap().parallel_entry.is_some())
            .then_some(verified[i].position_units);
        let result=workers[i].submit_checked(req.clone(),expected).await;
        (req,result)
    };
    let at=workers[0].now_ms();
    let mut next=s.clone();
    match result.and_then(|reply|apply_receipt(&mut next,reply,at)) {
        Ok(())=>{
            let recovery=prospective(&next)?;
            let immediate=recovery.current.is_none() && recovery.retry_after_ms<=at;
            save(s,store,next,at,"minimum_order_observed")?;
            note.clear();
            Ok(immediate)
        }
        Err(e)=>{
            *note=e.to_string();
            wait(s,store,at,QUERY,at>r.signed_expiry().saturating_add(60_000))
        }
    }
}

#[cfg(test)]
#[path="minimum_topup_tests.rs"]
mod tests;
#[cfg(test)]
#[path="minimum_entry_tests.rs"]
mod entry_tests;
